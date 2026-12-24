//! Shared limits for Bilibi's live-page transport.
//! The Web host and UI share these
//! limits, keeping JSON form events independent of the binary upload chunk size.

/// Maximum UTF-8 bytes in the complete encoded JSON intent, including its
/// request ID. One MiB carries multiple 10,000-character fields even with JSON
/// escaping (up to six bytes per UTF-16 code unit), while bounding each event.
pub const LIVE_EVENT_LIMIT: usize = 1024 * 1024;

/// Marks an element showing a key, a password or a link that grants access.
/// The host sends a live reply holding one uncompressed, because the size of
/// a compressed reply can give away what repeats in it. `SecretInput` and any
/// password field with a value carry it, and so does `copy_box(secret=true)`;
/// put it on the element yourself when a page shows such a value another way.
pub const SECRET_SHOWN: &str = "data-secret-shown";

/// The same refusal is served to the browser and returned by the host. A
/// refusal never clears the page, resets a form or enters a module handler.
pub const LIVE_EVENT_TOO_LARGE: &str = "This form is too large to send (maximum 1 MiB). Your draft is kept. Shorten the text and try again. Use a file upload for larger content.";

/// Short deterministic digest of a rendered page body (`<main id="app-content">`),
/// stamped on `#app` for HTTP loads so the initial live mount can skip re-rendering
/// and re-sending the shell when the body is unchanged.
pub fn body_digest(html: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(html.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &hash[..8] {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
