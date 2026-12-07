//! How stored bytes leave the server. Only public raster images render inline;
//! every other type, and every private file, downloads as an opaque octet
//! stream, except that a browser-playable audio file sent to a media element
//! ([`FileStream::player_delivery`]) keeps its audio type. All of them go
//! under a sandboxing policy with `nosniff`. The filename is percent-encoded (RFC 5987) so it
//! cannot inject headers. A stream may be one byte range of the file
//! ([`ByteRange`], [`Part`]).
use crate::{Error, Result};
use std::{
    io::{self, SeekFrom},
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf, Take},
    sync::OwnedSemaphorePermit,
};

const INLINE: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];
/// Audio types libmagic names that browsers play: only these keep their type
/// for a player, and they are the default of `media.audio_allowed_types`. An
/// operator may allow other audio types, which always download as octet streams.
pub(crate) const AUDIO: [&str; 13] = [
    "audio/mpeg",
    "audio/x-wav",
    "audio/wav",
    "audio/vnd.wave",
    "audio/ogg",
    "audio/opus",
    "audio/flac",
    "audio/x-flac",
    "audio/x-m4a",
    "audio/mp4",
    "audio/aac",
    "audio/x-hx-aac-adts",
    "audio/webm",
];
/// The longest `Range` value read; anything longer is ignored.
const MAX_RANGE_HEADER: usize = 64;

/// One byte range a client asked for (RFC 9110 §14.1.2), not yet checked
/// against the file: `bytes=first-last`, `bytes=first-` or `bytes=-suffix`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ByteRange {
    Between(u64, u64),
    From(u64),
    Suffix(u64),
}
impl ByteRange {
    /// One `Range` header value. `None` means serve the whole file, as RFC
    /// 9110 lets a server do: a malformed value, another unit, a number past
    /// `u64`, a last byte before the first, or several ranges (browsers ask
    /// for one; several would cost a multipart body for no player).
    pub fn parse(value: &str) -> Option<Self> {
        if value.len() > MAX_RANGE_HEADER {
            return None;
        }
        let value = value.trim();
        let (unit, spec) = value.split_once('=')?;
        if !unit.trim().eq_ignore_ascii_case("bytes") {
            return None;
        }
        let (first, last) = spec.trim().split_once('-')?;
        let number = |text: &str| {
            (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
                .then(|| text.parse::<u64>().ok())
                .flatten()
        };
        match (first.is_empty(), last.is_empty()) {
            (true, false) => number(last).map(Self::Suffix),
            (false, true) => number(first).map(Self::From),
            (false, false) => {
                let (first, last) = (number(first)?, number(last)?);
                (last >= first).then_some(Self::Between(first, last))
            }
            (true, true) => None,
        }
    }
    /// The part of a `size`-byte file this asks for: a last byte past the end
    /// is the end; a first byte at or past it, or an empty suffix, cannot be
    /// satisfied.
    pub(crate) fn resolve(self, size: u64) -> Part {
        let unsatisfiable = Part::Unsatisfiable { size };
        let Some(end) = size.checked_sub(1) else {
            return unsatisfiable;
        };
        match self {
            Self::Between(first, _) | Self::From(first) if first > end => unsatisfiable,
            Self::Between(first, last) => Part::Range {
                first,
                last: last.min(end),
                size,
            },
            Self::From(first) => Part::Range {
                first,
                last: end,
                size,
            },
            Self::Suffix(0) => unsatisfiable,
            Self::Suffix(length) => Part::Range {
                first: size - length.min(size),
                last: end,
                size,
            },
        }
    }
}

/// What a [`FileStream`] yields of its stored file of `size` bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Part {
    /// Every byte: `200 OK`.
    Whole,
    /// Bytes `first..=last`: `206 Partial Content` with
    /// `content-range: bytes {first}-{last}/{size}`.
    Range { first: u64, last: u64, size: u64 },
    /// No bytes: `416 Range Not Satisfiable` with `content-range: bytes */{size}`.
    Unsatisfiable { size: u64 },
}

pub struct StreamFile {
    pub bytes: Vec<u8>,
    pub filename: String,
    pub mime_type: Option<String>,
}
pub struct Delivery {
    pub content_type: String,
    pub headers: Vec<(&'static str, String)>,
}
impl StreamFile {
    pub fn delivery(&self, private: bool) -> Delivery {
        delivery(&self.filename, self.mime_type.as_deref(), private)
    }
}

/// A stored file opened for the Web host to send as it reads, never held in
/// memory whole: what [`crate::Media::open_signed_asset`] and
/// [`crate::Media::open_attachment`] return. It holds one of Media's stream
/// slots until the reader is dropped, and no database connection.
pub struct FileStream {
    pub filename: String,
    pub mime_type: Option<String>,
    /// The bytes the reader yields: send it as `content-length`.
    pub len: u64,
    /// Which part of the file the reader yields: [`Part::Whole`] unless the
    /// caller asked for a range.
    pub part: Part,
    pub(crate) reader: Take<File>,
    pub(crate) permit: OwnedSemaphorePermit,
}
impl FileStream {
    pub fn delivery(&self, private: bool) -> Delivery {
        delivery(&self.filename, self.mime_type.as_deref(), private)
    }
    /// The delivery for a request a media element made (`<audio>`, `<video>`:
    /// `Sec-Fetch-Dest: audio` or `video`): a browser-playable audio file
    /// keeps its type, `inline`, so the element can play it; anything else is
    /// [`FileStream::delivery`]`(true)`. Never for a page load: the sandbox
    /// policy would block a player document from loading the file anyway, so
    /// a navigation downloads it.
    pub fn player_delivery(&self) -> Delivery {
        let mime = self
            .mime_type
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let mut delivery = delivery(&self.filename, None, true);
        if AUDIO.contains(&mime.as_str()) {
            delivery.content_type = mime;
            for (name, value) in &mut delivery.headers {
                if *name == "content-disposition" {
                    *value = "inline".into();
                }
            }
        }
        delivery
    }
    /// Narrowed to what `range` asks of the file opened: the whole file
    /// without one, else the range's bytes or, when it cannot be satisfied,
    /// none. The file's opened length bounds it, so a file that grew is not
    /// read past it.
    pub(crate) async fn select(self, range: Option<ByteRange>) -> Result<Self> {
        let Some(range) = range else {
            return Ok(self);
        };
        let part = range.resolve(self.len);
        let (start, len) = match part {
            Part::Whole => return Ok(self),
            Part::Range { first, last, .. } => (first, last - first + 1),
            Part::Unsatisfiable { .. } => (0, 0),
        };
        let mut file = self.reader.into_inner();
        if len > 0 {
            file.seek(SeekFrom::Start(start))
                .await
                .map_err(|_| Error::StorageUnavailable)?;
        }
        Ok(Self {
            len,
            part,
            reader: file.take(len),
            ..self
        })
    }
    /// The bytes, `len` of them; the stream slot is freed when it drops.
    pub fn into_reader(self) -> impl AsyncRead + Send + Unpin + 'static {
        Reader {
            inner: self.reader,
            _permit: self.permit,
        }
    }
}
struct Reader {
    inner: Take<File>,
    _permit: OwnedSemaphorePermit,
}
impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(context, buffer)
    }
}

fn delivery(filename: &str, mime_type: Option<&str>, private: bool) -> Delivery {
    let mime = mime_type.unwrap_or("").trim().to_ascii_lowercase();
    let inline = !private && INLINE.contains(&mime.as_str());
    let disposition = if inline {
        "inline".into()
    } else {
        let filename: String = filename
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        format!("attachment; filename*=UTF-8''{filename}")
    };
    Delivery {
        content_type: if inline {
            mime
        } else {
            "application/octet-stream".into()
        },
        headers: vec![
            ("content-disposition", disposition),
            ("x-content-type-options", "nosniff".into()),
            (
                "content-security-policy",
                "default-src 'none'; sandbox".into(),
            ),
            ("cache-control", "private, no-store".into()),
        ],
    }
}
