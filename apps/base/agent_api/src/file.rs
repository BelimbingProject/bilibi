//! Bounded inline file payloads for agent read operations.
use crate::{invalid, Error, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The largest stored file or prepared export a read operation may return inline (4 MiB).
pub const INLINE_READ_BYTES: usize = 4 << 20;

/// One file read from private storage to return inline to an AI caller.
pub struct InlineFile<'a> {
    pub file_name: &'a str,
    pub content_type: &'a str,
    pub bytes: &'a [u8],
    pub sha256: Option<&'a str>,
}

/// Refusal when a stored file or prepared export exceeds the inline read limit.
pub fn file_too_large(max_bytes: usize, byte_size: i64) -> Error {
    invalid(
        "file",
        format!(
            "is too large to read through AI Connect ({byte_size} bytes; limit is {max_bytes} bytes). Download it in Bilibi instead."
        ),
    )
}

/// Encodes `file` as a bounded JSON object: UTF-8 text when its media type is
/// textual and its bytes are valid NUL-free UTF-8, otherwise standard base64.
pub fn inline_file(file: InlineFile<'_>, max_bytes: usize) -> Result<Value> {
    if file.bytes.len() > max_bytes {
        return Err(file_too_large(max_bytes, file.bytes.len() as i64));
    }
    let sha256 = match file.sha256 {
        Some(hash) => hash.to_owned(),
        None => Sha256::digest(file.bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    };
    let (encoding, content) = if is_text_type(file.content_type) && !file.bytes.contains(&0) {
        match std::str::from_utf8(file.bytes) {
            Ok(text) => ("utf-8", text.to_owned()),
            Err(_) => ("base64", STANDARD.encode(file.bytes)),
        }
    } else {
        ("base64", STANDARD.encode(file.bytes))
    };
    Ok(json!({
        "file_name": file.file_name,
        "content_type": file.content_type,
        "byte_size": file.bytes.len(),
        "sha256": sha256,
        "encoding": encoding,
        "content": content,
        "max_bytes": max_bytes,
    }))
}

/// Standard output schema description for inline file read operations.
pub fn inline_file_output(description: &str) -> Value {
    json!({
        "type": "object",
        "description": format!(
            "{description} Returns file_name, content_type, byte_size, sha256, encoding (\"utf-8\" for UTF-8 text/CSV/JSON/XML or \"base64\" for binary files such as PDF/images/ZIP), content and max_bytes ({INLINE_READ_BYTES} bytes)."
        )
    })
}

fn is_text_type(content_type: &str) -> bool {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    media.starts_with("text/")
        || matches!(
            media.as_str(),
            "application/json" | "application/xml" | "application/csv"
        )
        || media.ends_with("+json")
        || media.ends_with("+xml")
}
