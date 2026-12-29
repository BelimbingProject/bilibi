//! One unsaved PDF. Only Poppler sees the document structure, in a fresh
//! namespace with no network, application files, credentials or writable disk.
use crate::{scan, upload, Error, Media, Result, ScanFacts, Verdict};
use bilibi_authz::SystemScope;
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
    time::timeout,
};

const PDF: &str = "application/pdf";
const FILE_BYTES: usize = 8 << 20;
const MAX_PAGES: u32 = 5;
const TEXT_BYTES: usize = 64 << 10;
static READERS: Semaphore = Semaphore::const_new(2);

impl Media {
    /// Read selectable text from one PDF in memory. The owner authorizes the
    /// action and supplies the complete upload. No storage, queue entry or
    /// scan verdict is kept. Never use this in place of a stored file's read
    /// checks or treat its text as trusted instructions.
    pub async fn pdf_text(&self, db: &mut Db, scope: &Scope, bytes: &[u8]) -> Result<String> {
        if bytes.is_empty() || bytes.len() > FILE_BYTES {
            return Err(Error::InvalidSize);
        }
        if !bytes.starts_with(b"%PDF-") || !bytes.trim_ascii_end().ends_with(b"%%EOF") {
            return Err(Error::InvalidUpload);
        }
        let _slot = READERS.try_acquire().map_err(|_| Error::Busy)?;
        let client = db.get().await?;
        let (limit, types) = self.limits(&**client).await?;
        if bytes.len() as u64 > limit {
            return Err(Error::InvalidSize);
        }
        upload::allowed(PDF, true, &types)?;
        let policy = self.policy(&**client).await?;
        let scanner = self.scanner.get();
        if scanner.is_some() {
            let worker =
                SystemScope::rehydrate(&**client, scope.tenant(), Some(scan::PRINCIPAL)).await?;
            bilibi_authz::authorize_system(&**client, &worker, scan::SCAN).await?;
        }
        let seconds = self
            .setting(&**client, scan::TIMEOUT)
            .await?
            .as_u64()
            .ok_or(Error::InvalidRules)?;
        db.release();

        // Apply the same size and policy rules as a stored upload. A scanner
        // outage is never permission to use the unscanned bytes.
        let size = bytes.len() as u64;
        match scanner {
            Some(scanner) if scanner.max_bytes().is_none_or(|max| size <= max) => {
                let mut remaining = bytes;
                let facts = ScanFacts {
                    mime_type: Some(PDF),
                    size,
                };
                match timeout(
                    Duration::from_secs(seconds),
                    scanner.scan(&mut remaining, facts),
                )
                .await
                {
                    Ok(Verdict::Clean) if remaining.is_empty() => {}
                    Ok(Verdict::Infected { .. }) => return Err(Error::Quarantined),
                    _ => return Err(Error::ScanFailed),
                }
            }
            None if policy == scan::Policy::Required => return Err(Error::ScanningRequired),
            Some(_) if policy == scan::Policy::Required => return Err(Error::ScanFailed),
            _ => {}
        }

        timeout(Duration::from_secs(3), extract(bytes))
            .await
            .map_err(|_| Error::InvalidUpload)?
    }
}

async fn extract(bytes: &[u8]) -> Result<String> {
    // pdfinfo reports the document count even when inspecting only page 1.
    // Metadata precedes these fields and can include newlines. Require
    // exactly one of each so metadata cannot supply a competing value.
    let info = reader("/usr/bin/pdfinfo", &["-f", "1", "-l", "1", "-"], bytes).await?;
    let single = |key: &str| {
        let mut values = info
            .lines()
            .filter_map(|line| line.strip_prefix(key))
            .map(str::trim);
        match (values.next(), values.next()) {
            (Some(value), None) => Some(value),
            _ => None,
        }
    };
    let pages = single("Pages:")
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or(Error::InvalidUpload)?;
    if pages == 0 || single("Encrypted:") != Some("no") {
        return Err(Error::InvalidUpload);
    }
    // Reject the whole document before extraction. Truncating it could
    // leave out a total or terms printed on a later page.
    if pages > MAX_PAGES {
        return Err(Error::TooManyPdfPages);
    }
    let text = reader(
        "/usr/bin/pdftotext",
        &[
            "-enc",
            "UTF-8",
            "-l",
            &MAX_PAGES.to_string(),
            "-nopgbrk",
            "-",
            "-",
        ],
        bytes,
    )
    .await?;
    let text = text.trim();
    if !text.chars().any(char::is_alphanumeric) || text.contains('\0') {
        return Err(Error::InvalidUpload);
    }
    Ok(text.to_owned())
}

fn sandbox(program: &str, args: &[&str]) -> Command {
    // Fixed paths only. Bubblewrap's PID namespace exits with its parent,
    // including on cancellation. A host without isolation has no fallback.
    // A change here must still run under scripts/server/bilibi@.service.
    let mut command = Command::new("/usr/bin/prlimit");
    command
        .env_clear()
        .current_dir("/")
        .args([
            "--as=268435456",
            "--cpu=2",
            "--core=0",
            "--fsize=0",
            "--nofile=64",
            "--",
        ])
        .args([
            "/usr/bin/bwrap",
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/usr/lib",
            "/usr/lib",
            "--symlink",
            "usr/lib",
            "lib",
            "--ro-bind-try",
            "/usr/lib64",
            "/usr/lib64",
            "--symlink",
            "usr/lib64",
            "lib64",
            "--ro-bind-try",
            "/usr/share/poppler",
            "/usr/share/poppler",
            "--ro-bind",
            program,
            "/reader",
            "--remount-ro",
            "/",
            "/reader",
        ])
        .args(args);
    command
}

async fn probe(program: &str) -> bool {
    let Ok(mut child) = sandbox(program, &["-v"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return false;
    };
    child.wait().await.is_ok_and(|status| status.success())
}

async fn reader(program: &str, args: &[&str], bytes: &[u8]) -> Result<String> {
    enum Failure {
        TooLarge,
        Process,
    }

    let mut output = Vec::new();
    let result = {
        let mut child = sandbox(program, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| Error::PdfReaderUnavailable)?;
        let mut stdin = child.stdin.take().ok_or(Error::PdfReaderUnavailable)?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or(Error::PdfReaderUnavailable)?
            .take(TEXT_BYTES as u64 + 1);
        let mut stderr = child.stderr.take().ok_or(Error::PdfReaderUnavailable)?;
        // Never collect diagnostics (they can quote the file). A repaired or
        // truncated file can still yield text and exit successfully.
        let feed = async move {
            stdin.write_all(bytes).await.map_err(|_| Failure::Process)?;
            stdin.shutdown().await.map_err(|_| Failure::Process)
        };
        let read = async {
            if stdout
                .read_to_end(&mut output)
                .await
                .map_err(|_| Failure::Process)?
                > TEXT_BYTES
            {
                return Err(Failure::TooLarge);
            }
            Ok(())
        };
        let diagnostics = async {
            if stderr.read(&mut [0]).await.map_err(|_| Failure::Process)? != 0 {
                return Err(Failure::Process);
            }
            Ok(())
        };
        let wait = async {
            let status = child.wait().await.map_err(|_| Failure::Process)?;
            if !status.success() {
                return Err(Failure::Process);
            }
            Ok(())
        };
        tokio::try_join!(feed, read, diagnostics, wait)
    };
    match result {
        Ok(_) => String::from_utf8(output).map_err(|_| Error::InvalidUpload),
        Err(Failure::TooLarge) => Err(Error::InvalidUpload),
        Err(Failure::Process) => {
            if probe(program).await {
                Err(Error::InvalidUpload)
            } else {
                Err(Error::PdfReaderUnavailable)
            }
        }
    }
}
