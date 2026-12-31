//! A signed-in live socket and a working authenticator for walkthroughs that
//! prove a page's inline 2FA the way a browser uses it.
use bilibi_database::{Error, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

pub type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

pub struct Run {
    pub failures: u32,
}
impl Run {
    pub fn expect(&mut self, label: &str, ok: bool, saw: impl std::fmt::Display) {
        if ok {
            println!("ok    {label}: {saw}");
        } else {
            self.failures += 1;
            println!("FAIL  {label}: {saw}");
        }
    }
}
pub fn internal<E: std::fmt::Debug>(error: E) -> Error {
    eprintln!("walkthrough: {error:?}");
    Error::Internal
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut data = input.to_vec();
    let bits = (data.len() as u64) * 8;
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bits.to_be_bytes());
    let mut h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let n = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = n;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0; 20];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn totp(key: &str, offset: i64) -> String {
    let mut bits = 0u32;
    let mut count = 0;
    let mut decoded = Vec::new();
    for c in key.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let n = match c {
            b'A'..=b'Z' => c - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => panic!("invalid base32"),
        };
        bits = (bits << 5) | u32::from(n);
        count += 5;
        if count >= 8 {
            count -= 8;
            decoded.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    let mut inner = vec![0x36; 64];
    let mut outer = vec![0x5c; 64];
    for (i, byte) in decoded.iter().enumerate() {
        inner[i] ^= byte;
        outer[i] ^= byte;
    }
    let step = (jiff::Timestamp::now().as_second() / 30 + offset) as u64;
    inner.extend_from_slice(&step.to_be_bytes());
    outer.extend_from_slice(&sha1(&inner));
    let digest = sha1(&outer);
    let i = usize::from(digest[19] & 15);
    let n = u32::from_be_bytes(digest[i..i + 4].try_into().unwrap()) & 0x7fffffff;
    format!("{:06}", n % 1_000_000)
}

/// Opens the live socket at `live`: `/live` for a page in a tab of its own,
/// `/live?framed=true` for one in a workspace tile.
pub async fn connect(addr: &str, host: &str, token: &str, live: &str) -> Result<Socket> {
    let mut request = format!("ws://{addr}{live}")
        .into_client_request()
        .map_err(internal)?;
    let headers = request.headers_mut();
    headers.insert("Origin", host.parse().map_err(internal)?);
    headers.insert(
        "Cookie",
        format!("__Host-bilibi_session={token}")
            .parse()
            .map_err(internal)?,
    );
    Ok(tokio_tungstenite::connect_async(request)
        .await
        .map_err(internal)?
        .0)
}

pub async fn ask(socket: &mut Socket, intent: Value) -> Result<Value> {
    let id = intent["request_id"].clone();
    socket
        .send(Message::text(intent.to_string()))
        .await
        .map_err(internal)?;
    loop {
        match tokio::time::timeout(Duration::from_secs(20), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let reply: Value = serde_json::from_str(&text).map_err(internal)?;
                if reply["request_id"] == id {
                    return Ok(reply);
                }
            }
            Ok(Some(Ok(_))) => continue,
            other => {
                eprintln!("walkthrough: no reply to request {id}: {other:?}");
                return Err(Error::Internal);
            }
        }
    }
}

pub fn html(reply: &Value) -> &str {
    reply["html"].as_str().unwrap_or_default()
}
