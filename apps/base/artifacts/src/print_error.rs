//! The one place that says why a print failed when an administrator fixes it:
//! the PDF engine is missing or too slow. Every module that prints for a
//! person uses it, so the reason reads the same on every page.
use crate::Error;

impl Error {
    /// A print's error as the page that asked for the PDF answers it:
    /// `.map_err(bilibi_artifacts::Error::into_print_error)`. A missing or
    /// timed-out engine is a refusal that says so, a database error (access
    /// denied, not found) passes through, and anything else stays an internal
    /// error.
    pub fn into_print_error(self) -> bilibi_database::Error {
        match self {
            Self::PdfEngineUnavailable => bilibi_database::Error::refused("The PDF engine (Chromium) on the server is not set up, so this PDF cannot be made. Ask your administrator to install Chromium or set PDF Chromium executable in Settings."),
            Self::PdfTimeout => bilibi_database::Error::refused("The PDF engine (Chromium) on the server took too long, so this PDF was not made. Try again. If the PDF fails again, ask your administrator to raise PDF browser start timeout or PDF render timeout in Settings."),
            Self::Database(error) => error,
            _ => bilibi_database::Error::Internal,
        }
    }
}
