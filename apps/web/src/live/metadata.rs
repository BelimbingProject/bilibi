//! What a refusal needs from a message the socket will not decode.

use serde::Deserialize;

#[derive(Default, Deserialize)]
pub(super) struct Metadata {
    pub(super) request_id: Option<u64>,
    pub(super) target: Option<String>,
}

/// Deserialize metadata only: ignored payloads are skipped, not allocated as a
/// Value or delivered to a page handler.
pub(super) fn metadata(text: &str) -> Metadata {
    serde_json::from_str(text).unwrap_or_default()
}
