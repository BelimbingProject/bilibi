//! Deflate for bodies that carry credentials.
use std::ops::Range;

use flate2::{Compress, Compression, FlushCompress, Status};

pub(crate) const LEVEL: u8 = 4;

pub(crate) fn ranges<'a>(
    text: &str,
    tokens: impl IntoIterator<Item = &'a str>,
) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    for token in tokens {
        ranges.extend(
            text.match_indices(token)
                .map(|(start, value)| start..start + value.len()),
        );
    }

    // Media stream credentials can also appear in a brand image or avatar URL.
    let stream = "/stream?token=v1.";
    for (offset, _) in text.match_indices(stream) {
        let start = offset + stream.len();
        let rest = &text[start..];
        let Some((tenant, rest)) = rest.split_once('.') else {
            continue;
        };
        let Some((expires, rest)) = rest.split_once('.') else {
            continue;
        };
        if tenant.parse::<i64>().is_ok()
            && expires.parse::<u64>().is_ok()
            && rest
                .as_bytes()
                .get(..64)
                .is_some_and(|tag| tag.iter().all(u8::is_ascii_hexdigit))
        {
            let tag = start + tenant.len() + expires.len() + 2;
            ranges.push(tag..tag + 64);
        }
    }
    ranges.sort_unstable_by_key(|range| range.start);
    ranges
}

/// Append a raw deflate stream with the supplied ranges in stored blocks.
/// Ranges must be ordered, disjoint and on character boundaries.
pub(crate) fn pack(
    text: &str,
    protected: impl IntoIterator<Item = Range<usize>>,
    mut out: Vec<u8>,
) -> Option<Vec<u8>> {
    let mut deflate = Compress::new(Compression::new(u32::from(LEVEL)), false);
    let mut end = 0;
    for range in protected {
        let value = text.get(range.clone())?;
        let length = u16::try_from(value.len()).ok()?;
        let before = text.get(end..range.start)?;
        if !before.is_empty() {
            feed(&mut deflate, before, &mut out, FlushCompress::None)?;
            feed(&mut deflate, "", &mut out, FlushCompress::Full)?;
        }
        out.push(0);
        out.extend(length.to_le_bytes());
        out.extend((!length).to_le_bytes());
        out.extend(value.as_bytes());
        end = range.end;
    }
    feed(
        &mut deflate,
        text.get(end..)?,
        &mut out,
        FlushCompress::Finish,
    )?;
    Some(out)
}

fn feed(deflate: &mut Compress, text: &str, out: &mut Vec<u8>, flush: FlushCompress) -> Option<()> {
    let mut left = text.as_bytes();
    loop {
        out.reserve(4096);
        let before = deflate.total_in();
        let status = deflate.compress_vec(left, out, flush).ok()?;
        left = &left[usize::try_from(deflate.total_in() - before).ok()?..];
        let done = match flush {
            FlushCompress::Finish => status == Status::StreamEnd,
            _ => left.is_empty() && out.len() < out.capacity(),
        };
        if done {
            return Some(());
        }
    }
}
