//! Upload inspection. The MIME type comes from libmagic (the `file` command)
//! reading the bytes the server holds, never from a client filename or claimed
//! content type. The command gets an argument list and stdin: no shell, no
//! caller-selected executable, no temporary file. A streamed upload
//! ([`receive`]) is inspected from its first bytes before it is written, then
//! counted and hashed chunk by chunk as it goes to disk, never held whole.
use crate::{storage, Error, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
};

/// libmagic's default `bytes` limit (7 MiB since file 5.40): it reads no
/// further from a pipe, so this prefix gets the verdict the whole file would.
const MAGIC_PREFIX: u64 = 7 * 1024 * 1024;
/// Bytes read from a streamed upload and written per step.
const CHUNK: usize = 64 * 1024;

/// Markup a browser would execute if served inline. Always refused.
const ACTIVE_TYPES: [&str; 8] = [
    "image/svg+xml",
    "text/html",
    "application/xhtml+xml",
    "application/xml",
    "text/xml",
    "text/javascript",
    "application/javascript",
    "application/x-javascript",
];

pub struct Upload {
    pub filename: String,
    pub bytes: Vec<u8>,
}
/// A file read from `reader` as it arrives (a recording a connector fetches)
/// rather than held in memory: see [`crate::Media::upload_attachment_stream`].
/// `sha256` is the digest the sender declared, if any; a file whose bytes do
/// not hash to it is refused and removed.
pub struct StreamUpload<R> {
    pub filename: String,
    pub reader: R,
    pub sha256: Option<[u8; 32]>,
}
/// A subject owner may narrow, never widen, the operator's limits.
#[derive(Clone, Debug, Default)]
pub struct Rules {
    pub max_bytes: Option<u64>,
    pub allowed_mime_types: Option<Vec<String>>,
}
pub struct Inspected {
    pub filename: String,
    pub mime_type: String,
    pub size: i64,
}

#[derive(Clone, Copy)]
pub struct Limits<'a> {
    pub max_bytes: u64,
    pub attachment_types: &'a [String],
}

pub fn is_active(mime: &str) -> bool {
    ACTIVE_TYPES.contains(&mime)
}
/// Active content is refused everywhere; attachments also need the allowlist.
pub fn allowed(mime: &str, attachment: bool, types: &[String]) -> Result<()> {
    if is_active(mime) || (attachment && !types.iter().any(|allowed| allowed == mime)) {
        return Err(Error::DisallowedType);
    }
    Ok(())
}

/// The operator's ceiling, narrowed by the owner's own.
fn maximum(rules: &Rules, limits: &Limits<'_>) -> Result<u64> {
    if rules.max_bytes == Some(0) {
        return Err(Error::InvalidRules);
    }
    Ok(rules
        .max_bytes
        .map_or(limits.max_bytes, |own| own.min(limits.max_bytes)))
}
/// The detected type against active content, the allow-list and the owner's own list.
fn check_type(mime: &str, attachment: bool, rules: &Rules, limits: &Limits<'_>) -> Result<()> {
    allowed(mime, attachment, limits.attachment_types)?;
    if rules
        .allowed_mime_types
        .as_ref()
        .is_some_and(|types| !types.iter().any(|allowed| allowed == mime))
    {
        return Err(Error::DisallowedType);
    }
    Ok(())
}

pub(crate) async fn inspect_bytes(
    filename: &str,
    bytes: &[u8],
    attachment: bool,
    rules: &Rules,
    limits: Limits<'_>,
) -> Result<Inspected> {
    let maximum = maximum(rules, &limits)?;
    let size = bytes.len() as u64;
    if size == 0 || size > maximum {
        return Err(Error::InvalidSize);
    }
    let mime = detect(bytes).await?;
    check_type(&mime, attachment, rules, &limits)?;
    Ok(Inspected {
        filename: clean_filename(filename),
        mime_type: mime,
        size: size as i64,
    })
}

pub async fn inspect(
    upload: &Upload,
    attachment: bool,
    rules: &Rules,
    limits: Limits<'_>,
) -> Result<Inspected> {
    inspect_bytes(&upload.filename, &upload.bytes, attachment, rules, limits).await
}

/// Reads a streamed attachment into a new file at `disk`/`key`. Its type is
/// detected and checked from its first bytes before anything is written;
/// then every chunk is counted against the ceiling (one byte over refuses
/// at once) and hashed, and the declared SHA-256 is compared at the end. Any
/// refusal or read failure removes the partial file. Holds at most the
/// libmagic prefix and one chunk in memory, and no database connection.
pub(crate) async fn receive<R: AsyncRead + Unpin>(
    upload: StreamUpload<R>,
    rules: &Rules,
    limits: Limits<'_>,
    roots: &Value,
    disk: &str,
    key: &str,
) -> Result<Inspected> {
    let maximum = maximum(rules, &limits)?;
    let StreamUpload {
        filename,
        mut reader,
        sha256,
    } = upload;
    // One byte past the ceiling is enough to refuse a file that is too large.
    let mut prefix = Vec::new();
    (&mut reader)
        .take(MAGIC_PREFIX.min(maximum.saturating_add(1)))
        .read_to_end(&mut prefix)
        .await
        .map_err(|_| Error::InvalidUpload)?;
    let mut size = prefix.len() as u64;
    if size == 0 || size > maximum {
        return Err(Error::InvalidSize);
    }
    let mime = detect(&prefix).await?;
    check_type(&mime, true, rules, &limits)?;
    let mut file = storage::create(roots, disk, key).await?;
    let mut hasher = Sha256::new();
    hasher.update(&prefix);
    let written = async {
        file.write(&prefix).await?;
        drop(prefix);
        let mut chunk = vec![0; CHUNK];
        loop {
            let read = reader
                .read(&mut chunk)
                .await
                .map_err(|_| Error::InvalidUpload)?;
            if read == 0 {
                break;
            }
            size = size.saturating_add(read as u64);
            if size > maximum {
                return Err(Error::InvalidSize);
            }
            hasher.update(&chunk[..read]);
            file.write(&chunk[..read]).await?;
        }
        Ok(())
    }
    .await;
    let digest = hasher.finalize();
    let refused = written.err().or_else(|| {
        sha256
            .is_some_and(|declared| declared.as_slice() != digest.as_slice())
            .then_some(Error::InvalidUpload)
    });
    if let Some(error) = refused {
        file.abandon().await;
        return Err(error);
    }
    file.finish().await?;
    Ok(Inspected {
        filename: clean_filename(&filename),
        mime_type: mime,
        size: size as i64,
    })
}

/// Browsers can send a path; keep the last segment, drop control characters,
/// and fit the 255-character column.
pub fn clean_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base.chars().filter(|c| !c.is_control()).take(255).collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "upload".into()
    } else {
        cleaned
    }
}

/// libmagic's verdict, normalized to a bare lowercase `type/subtype`.
pub async fn detect(bytes: &[u8]) -> Result<String> {
    let mut child = Command::new("file")
        .args(["--brief", "--mime-type", "--", "-"])
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Error::MimeDetectionUnavailable,
            _ => Error::InvalidUpload,
        })?;
    let mut stdin = child.stdin.take().ok_or(Error::InvalidUpload)?;
    // `file` reads a prefix and may exit first; a closed pipe is not a failure.
    let feed = async move {
        let _ = stdin.write_all(bytes).await;
        drop(stdin);
    };
    let (_, output) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(feed, child.wait_with_output())
    })
    .await
    .map_err(|_| Error::InvalidUpload)?;
    let output = output.map_err(|_| Error::InvalidUpload)?;
    if !output.status.success() {
        return Err(Error::InvalidUpload);
    }
    let mime = String::from_utf8_lossy(&output.stdout)
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let valid = mime.len() <= 255
        && mime.split_once('/').is_some_and(|(kind, subtype)| {
            !kind.is_empty()
                && !subtype.is_empty()
                && mime
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/+-._".contains(&b))
        });
    if valid {
        Ok(mime)
    } else {
        Err(Error::InvalidUpload)
    }
}
