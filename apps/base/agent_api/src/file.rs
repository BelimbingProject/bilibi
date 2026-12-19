//! Bounded inline file payloads for agent read and write operations, plus
//! borrowed file references for live-page contract submissions.
use crate::{invalid, Error, Result, WriteHandler, INLINE_FILE_BASE64, INLINE_FILE_BYTES};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The largest stored file or prepared export a read operation may return inline (4 MiB).
pub const INLINE_READ_BYTES: usize = 4 << 20;

/// Maximum files accepted in a single contract submission or inline file array.
pub const MAX_CONTRACT_FILES: usize = bilibi_ui::upload::MAX_ENTRIES;

/// One decoded file carried into a contract write (deliberately without a
/// caller-claimed content type, disk, or path).
#[derive(Clone, Debug)]
pub struct ContractFile {
    pub filename: String,
    pub bytes: Vec<u8>,
}

impl ContractFile {
    pub fn as_ref(&self) -> ContractFileRef<'_> {
        ContractFileRef {
            filename: &self.filename,
            bytes: &self.bytes,
        }
    }
}

/// Borrowed view of one file submitted to a write contract (deliberately
/// without a caller-claimed content type, disk, or path).
#[derive(Clone, Copy, Debug)]
pub struct ContractFileRef<'a> {
    pub filename: &'a str,
    pub bytes: &'a [u8],
}

impl<'a> From<&'a ContractFile> for ContractFileRef<'a> {
    fn from(file: &'a ContractFile) -> Self {
        file.as_ref()
    }
}

impl<'a> From<bilibi_ui::upload::ReadyFile<'a>> for ContractFileRef<'a> {
    fn from(file: bilibi_ui::upload::ReadyFile<'a>) -> Self {
        Self {
            filename: file.name,
            bytes: file.bytes,
        }
    }
}

/// Whether `input[field]` carries one or more inline base64 files.
pub fn has_inline_files(input: &Value, field: &str) -> bool {
    input
        .get(field)
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
}

/// Total base64 character count across inline file items under `input[field]`,
/// for [`crate::WriteHandler::inline_file_len`]. An item without content still
/// counts as one, so a list that names files never reads as carrying none.
pub fn inline_files_len(input: &Value, field: &str) -> usize {
    input
        .get(field)
        .and_then(Value::as_array)
        .map_or(0, |items| {
            items.iter().fold(0usize, |total, item| {
                total.saturating_add(item["content"].as_str().map_or(1, |text| text.len().max(1)))
            })
        })
}

/// Validates and decodes an array of `{ file_name, content }` base64 file
/// objects under `input[field]`. Checks count, file names, and cumulative
/// base64 encoded length (`<= INLINE_FILE_BASE64`) before decoding any bytes,
/// then enforces cumulative decoded size (`<= INLINE_FILE_BYTES`) and
/// non-empty content per file.
pub fn decode_inline_files(
    input: &Value,
    field: &str,
    max_files: usize,
) -> Result<Vec<ContractFile>> {
    let Some(value) = input.get(field).filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid(field, "must be a list of files"));
    };
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let limit = max_files.min(MAX_CONTRACT_FILES);
    if items.len() > limit {
        let message = match limit {
            0 => "does not accept files".into(),
            1 => "must contain at most 1 file".into(),
            n => format!("must contain at most {n} files"),
        };
        return Err(invalid(field, message));
    }

    let mut validated = Vec::with_capacity(items.len());
    let mut total_b64 = 0usize;
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            return Err(invalid(
                &format!("{field}.{index}"),
                "must be an object with file_name and content",
            ));
        }
        let name_path = format!("{field}.{index}.file_name");
        let Some(raw_name) = item.get("file_name").and_then(Value::as_str) else {
            return Err(invalid(&name_path, "is required"));
        };
        if raw_name.chars().any(char::is_control) {
            return Err(invalid(&name_path, "must not contain control characters"));
        }
        let filename = raw_name.trim();
        if filename.is_empty() {
            return Err(invalid(&name_path, "must not be blank"));
        }
        if filename.chars().count() > 255 {
            return Err(invalid(&name_path, "must be at most 255 characters"));
        }
        let content_path = format!("{field}.{index}.content");
        let Some(content) = item.get("content").and_then(Value::as_str) else {
            return Err(invalid(&content_path, "is required as base64"));
        };
        if content.is_empty() {
            return Err(invalid(&content_path, "must not be empty"));
        }
        if content.len() > INLINE_FILE_BASE64 {
            return Err(invalid(
                &content_path,
                format!("must be at most 8 MiB ({INLINE_FILE_BYTES} bytes) decoded"),
            ));
        }
        total_b64 = total_b64.saturating_add(content.len());
        if total_b64 > INLINE_FILE_BASE64 {
            return Err(invalid(
                field,
                format!(
                    "total file content must be at most 8 MiB ({INLINE_FILE_BYTES} bytes) decoded"
                ),
            ));
        }
        validated.push((filename, content));
    }

    let mut decoded = Vec::with_capacity(validated.len());
    let mut total_bytes = 0usize;
    for (index, (filename, content)) in validated.into_iter().enumerate() {
        let content_path = format!("{field}.{index}.content");
        let bytes = STANDARD
            .decode(content)
            .map_err(|_| invalid(&content_path, "is not valid base64"))?;
        if bytes.is_empty() {
            return Err(invalid(&content_path, "must not be empty"));
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > INLINE_FILE_BYTES {
            return Err(invalid(
                field,
                format!(
                    "total file content must be at most 8 MiB ({INLINE_FILE_BYTES} bytes) decoded"
                ),
            ));
        }
        decoded.push(ContractFile {
            filename: filename.to_owned(),
            bytes,
        });
    }
    Ok(decoded)
}

/// Shared JSON Schema node for an inline base64 files array whose `content`
/// fields are marked `writeOnly: true` so dry runs and review records scrub
/// raw file bytes automatically.
pub fn inline_files_schema(description: &str) -> Value {
    json!({
        "type": "array",
        "description": description,
        "items": {
            "type": "object",
            "required": ["file_name", "content"],
            "properties": {
                "file_name": {
                    "type": "string",
                    "maxLength": 255,
                    "description": "Original file name"
                },
                "content": {
                    "type": "string",
                    "writeOnly": true,
                    "maxLength": INLINE_FILE_BASE64,
                    "description": "File bytes as standard base64 (cumulative total at most 8 MiB decoded)"
                }
            }
        }
    })
}

/// Refuses `review_entries` when inline base64 files are supplied under
/// `field`: callers carrying inline files use `plan` and `commit`.
pub fn refuse_review_files(input: &Value, field: &str) -> Result<()> {
    if has_inline_files(input, field) {
        return Err(invalid(
            field,
            "cannot go through a review card; use plan and commit",
        ));
    }
    Ok(())
}

fn carries_files(owner: &dyn WriteHandler, input: &Value) -> bool {
    owner.accepts_files() && owner.inline_file_len(input) > 0
}

/// Refuses a write that is about to commit without the files its caller sent:
/// the handler accepts files, `input` carries inline ones and
/// [`WriteHandler::prepare_with_files`] staged nothing for them. Every door
/// calls it right before `commit_prepared`, so a save never reports success
/// after dropping a file.
pub(crate) fn require_staged(
    owner: &dyn WriteHandler,
    input: &Value,
    staged: Option<&Value>,
) -> Result<()> {
    if staged.is_none() && carries_files(owner, input) {
        return Err(not_stored());
    }
    Ok(())
}

pub(crate) fn not_stored() -> Error {
    invalid(
        "files",
        "the files were not stored, so nothing was saved; send the write without files, or ask an administrator to check this operation",
    )
}

/// Refuses inline files at a queued job's door, which holds its transaction
/// and so stages nothing ([`WriteHandler::prepare`]).
pub(crate) fn refuse_files_in_job(owner: &dyn WriteHandler, input: &Value) -> Result<()> {
    if carries_files(owner, input) {
        return Err(invalid(
            "files",
            "a background job cannot attach files; attach them on the page or through plan and commit",
        ));
    }
    Ok(())
}

/// Refuses inline files on a step that links to an earlier step's new record:
/// such a step is never prepared, so its files could not be stored.
pub(crate) fn refuse_files_on_linked_step(owner: &dyn WriteHandler, input: &Value) -> Result<()> {
    if carries_files(owner, input) {
        return Err(invalid(
            "files",
            "cannot be sent on a step that uses a new record from an earlier step; save that record first, then send this step with its ID",
        ));
    }
    Ok(())
}

/// The inline file list ([`inline_files_schema`]) in a file-accepting
/// handler's input that its [`WriteHandler::inline_file_len`] does not count.
/// Boot refuses such a handler: the checks above would not see its files.
pub(crate) fn uncounted_files(owner: &dyn WriteHandler, schema: &Value) -> Option<String> {
    if !owner.accepts_files() {
        return None;
    }
    schema["properties"]
        .as_object()?
        .iter()
        .filter(|(_, field)| field["items"]["properties"]["content"]["writeOnly"] == true)
        .map(|(name, _)| name)
        .find(|name| {
            let sample = json!({ name.as_str(): [{ "file_name": "a", "content": "AAAA" }] });
            owner.inline_file_len(&sample) == 0
        })
        .cloned()
}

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
