//! One live reply as a socket frame: JSON text, or that JSON deflated (raw
//! deflate) in a binary frame for a browser that asked for it
//! (`docs/live-pages.md`, "Compressed replies").
//!
//! The size of compressed text tells an onlooker how much of it repeats, so a
//! secret must never be compressed next to words somebody else can choose:
//!
//! * Every reply is compressed alone. Nothing is remembered from an earlier one.
//! * The session's form token is stored as it is, and the text before and after
//!   it is compressed apart, so nothing is ever compared with the token.
//! * A reply that shows a key, a password or an access link is not compressed.
//!   The element holding it carries [`SECRET_SHOWN`].
use axum::extract::ws::Message;
use bilibi_ui::SECRET_SHOWN;
use flate2::{Compress, Compression, FlushCompress, Status};
use std::collections::HashMap;

/// Below this a reply fits one packet either way.
const SMALL: usize = 1024;
/// The level the host compresses pages at (`router`): about 5 ms for 600 KB.
const LEVEL: u32 = 4;

/// Whether the page that opened this socket can unpack a reply. One that does
/// not say so (an old browser, a page loaded before an update) gets text.
pub(crate) fn accepted(options: &HashMap<String, String>) -> bool {
    options.get("deflate").is_some_and(|value| value == "1")
}

pub(crate) fn frame(text: String, token: &str, deflate: bool) -> Message {
    if !deflate || text.len() < SMALL || token.is_empty() || text.contains(SECRET_SHOWN) {
        return Message::Text(text.into());
    }
    match pack(&text, token) {
        Some(bytes) => Message::Binary(bytes.into()),
        None => Message::Text(text.into()),
    }
}

/// `text` as one raw deflate stream in which each `token` is a stored block.
/// The full flush before it empties the compressor's memory and ends on a
/// whole byte, so no text after a token refers to anything before it.
fn pack(text: &str, token: &str) -> Option<Vec<u8>> {
    let length = u16::try_from(token.len()).ok()?;
    let mut deflate = Compress::new(Compression::new(LEVEL), false);
    let mut out = Vec::with_capacity(text.len() / 6);
    let mut parts = text.split(token);
    feed(&mut deflate, parts.next()?, &mut out, FlushCompress::None)?;
    for part in parts {
        feed(&mut deflate, "", &mut out, FlushCompress::Full)?;
        out.push(0);
        out.extend(length.to_le_bytes());
        out.extend((!length).to_le_bytes());
        out.extend(token.as_bytes());
        feed(&mut deflate, part, &mut out, FlushCompress::None)?;
    }
    feed(&mut deflate, "", &mut out, FlushCompress::Finish)?;
    Some(out)
}

fn feed(deflate: &mut Compress, text: &str, out: &mut Vec<u8>, flush: FlushCompress) -> Option<()> {
    let mut left = text.as_bytes();
    loop {
        out.reserve(4096);
        let before = deflate.total_in();
        let status = deflate.compress_vec(left, out, flush).ok()?;
        left = &left[usize::try_from(deflate.total_in() - before).ok()?..];
        // Room left over means the compressor had nothing more to write.
        let done = match flush {
            FlushCompress::Finish => status == Status::StreamEnd,
            _ => left.is_empty() && out.len() < out.capacity(),
        };
        if done {
            return Some(());
        }
    }
}
