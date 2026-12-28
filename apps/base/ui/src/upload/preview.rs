//! The chosen file shown beside the fields a person types from it, before
//! anything is saved. The browser draws it from the file it already has
//! (`UploadPreview` in `assets/upload.js`), so no route serves an unsaved file.
use super::{UploadEntry, Uploads};
use crate::Html;
use askama::Template;

/// One chosen file, shown in place. Built by [`Uploads::preview`].
#[derive(Debug)]
pub struct UploadPreview<'a> {
    pub id: String,
    pub entry: &'a UploadEntry,
}

impl Uploads {
    /// The preview of the first file chosen in one input that was not refused,
    /// or `None` while there is none. `id` names the preview on its page.
    pub fn preview(&self, name: &str, id: &str) -> Option<UploadPreview<'_>> {
        self.entries
            .iter()
            .find(|entry| entry.upload == name && entry.valid())
            .map(|entry| UploadPreview {
                // Another file is another element, so its hook starts afresh.
                id: format!("{id}-{}", entry.id),
                entry,
            })
    }
}

/// A form (`body`) with the chosen file beside it from the `lg` breakpoint,
/// and above it, folded to one line that stays in reach, on anything
/// narrower. Render it with `preview: None` too, so choosing a file adds the
/// preview without rebuilding the form. In a dialog, use
/// [`crate::ModalWidth::Document`] while there is a preview.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::beside_upload(id=id, preview=preview) %}{{ body|safe }}{% endcall %}"#,
    ext = "html"
)]
pub struct BesideUpload<'a> {
    pub id: &'a str,
    pub preview: Option<UploadPreview<'a>>,
    pub body: Html,
}
