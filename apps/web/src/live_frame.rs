//! One live reply as a socket frame: JSON text, or that JSON deflated (raw
//! deflate) in a binary frame for a browser that asked for it
//! (`docs/live-pages.md`, "Compressed replies").
//!
//! Form and media credentials use the shared protected deflate encoder.
//! Replies marked with `SECRET_SHOWN` travel as text.
use crate::protected_deflate;
use axum::extract::ws::Message;
use bilibi_ui::SECRET_SHOWN;
use std::collections::HashMap;

/// Below this a reply fits one packet either way.
const SMALL: usize = 1024;
/// Whether the page that opened this socket can unpack a reply. One that does
/// not say so (an old browser, a page loaded before an update) gets text.
pub(crate) fn accepted(options: &HashMap<String, String>) -> bool {
    options.get("deflate").is_some_and(|value| value == "1")
}

pub(crate) fn frame(text: String, token: &str, deflate: bool) -> Message {
    if !deflate || text.len() < SMALL || token.is_empty() || text.contains(SECRET_SHOWN) {
        return Message::Text(text.into());
    }
    let protected = protected_deflate::ranges(&text, [token]);
    match protected_deflate::pack(&text, protected, Vec::with_capacity(text.len() / 6)) {
        Some(bytes) => Message::Binary(bytes.into()),
        None => Message::Text(text.into()),
    }
}
