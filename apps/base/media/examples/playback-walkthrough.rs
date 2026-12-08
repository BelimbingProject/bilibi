//! Manual walkthrough of streamed attachments and ranged playback against an
//! explicitly supplied disposable DB. It prints outcomes and exits non-zero
//! when a proof fails.
//!
//! `prepare` (default) configures a private disk and two fixture subject
//! owners: `walkthrough.recording`, which accepts audio, and
//! `walkthrough.memo`, which does not. It streams a 200 MiB WAV recording into
//! Media while measuring the process's peak memory, shows the streamed
//! refusals (audio where the subject does not accept it, one byte over the
//! ceiling, a wrong SHA-256, active content, an empty file, a reader that
//! fails), each leaving no file behind, then opens the recording whole and in
//! byte ranges, an unsatisfiable range, the inline audio headers, the
//! download audit for ranged reads, and an owner refusal that yields nothing.
//! With both size settings lowered it then reads the recording back and has a
//! scanner read it, measuring peak memory again. It ends by printing the recording's id. `serve` then runs the real Bilibi
//! host with the same fixture owners, so `/media/attachments/{public_id}`
//! can be played and fetched in byte ranges with a session cookie.
use bilibi_database::{MutationBoundary, Result as DbResult};
use bilibi_media::{
    AttachmentSubject, ByteRange, Media, Part, Rules, ScanFacts, ScanFuture, Scanner, StreamUpload,
    Subject, SubjectAction, SubjectOwner, Verdict, SUBJECTS,
};
use bilibi_module_registry::{Contribution, Provenance, Services};
use bilibi_queue::{Config, Executor};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{Authentication, ProofClient, ProofFuture, Scope};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    io,
    os::unix::fs::PermissionsExt,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio_postgres::Client;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const RECORDING: &str = "walkthrough.recording";
const MEMO: &str = "walkthrough.memo";
/// The streamed recording: 200 MiB, under the 256 MiB default ceiling.
const RECORDING_BYTES: u64 = 200 * 1024 * 1024;
/// Peak memory a 200 MiB stream may add; it holds at most 7 MiB at once.
const MEMORY_BUDGET: u64 = 48 * 1024 * 1024;

/// Fixture owner, not a production adapter: a row is live while it is open in
/// the scope's tenant and does not deny the action. It reads the row on every
/// call, so changing the row changes the very next answer.
struct Rows {
    audio: bool,
}
impl SubjectOwner for Rows {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        action: SubjectAction,
        subject_id: &'a str,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let action = format!("{action:?}").to_lowercase();
            let live = client
                .query_opt(
                    "SELECT 1 FROM walkthrough_recordings WHERE id=$1 AND tenant_id=$2 AND open AND NOT ($3 = ANY(denied))",
                    &[&subject_id, &scope.tenant(), &action],
                )
                .await?;
            live.map(|_| ()).ok_or(bilibi_database::Error::Forbidden)
        })
    }
    fn accepts_audio(&self) -> bool {
        self.audio
    }
}
static RECORDINGS: Rows = Rows { audio: true };
static MEMOS: Rows = Rows { audio: false };
inventory::submit! { Contribution::new(SUBJECTS, RECORDING, Provenance { module: "base/media", source: file!(), line: line!() }, &Subject { owner: &RECORDINGS }) }
inventory::submit! { Contribution::new(SUBJECTS, MEMO, Provenance { module: "base/media", source: file!(), line: line!() }, &Subject { owner: &MEMOS }) }

/// A 16-bit mono 8 kHz WAV of a 400 Hz tone, `len` bytes long in all,
/// produced as it is read: no buffer the size of the file ever exists.
struct Wav {
    len: u64,
    at: u64,
    /// Fail with an I/O error once this many bytes were read.
    fail_at: Option<u64>,
}
impl Wav {
    fn new(len: u64) -> Self {
        Self {
            len,
            at: 0,
            fail_at: None,
        }
    }
    /// One period of the tone: 20 samples of 16-bit little-endian PCM.
    fn period() -> &'static [u8; 40] {
        static PERIOD: std::sync::OnceLock<[u8; 40]> = std::sync::OnceLock::new();
        PERIOD.get_or_init(|| {
            let mut period = [0; 40];
            for sample in 0..20 {
                let phase = sample as f64 / 20.0;
                let value = ((phase * std::f64::consts::TAU).sin() * 8000.0) as i16;
                period[sample * 2..sample * 2 + 2].copy_from_slice(&value.to_le_bytes());
            }
            period
        })
    }
    fn header(len: u64) -> [u8; 44] {
        let data = (len - 44) as u32;
        let mut header = Vec::with_capacity(44);
        header.extend_from_slice(b"RIFF");
        header.extend_from_slice(&(data + 36).to_le_bytes());
        header.extend_from_slice(b"WAVEfmt ");
        header.extend_from_slice(&16u32.to_le_bytes());
        header.extend_from_slice(&1u16.to_le_bytes()); // PCM
        header.extend_from_slice(&1u16.to_le_bytes()); // mono
        header.extend_from_slice(&8000u32.to_le_bytes());
        header.extend_from_slice(&16000u32.to_le_bytes());
        header.extend_from_slice(&2u16.to_le_bytes());
        header.extend_from_slice(&16u16.to_le_bytes());
        header.extend_from_slice(b"data");
        header.extend_from_slice(&data.to_le_bytes());
        let mut out = [0; 44];
        out.copy_from_slice(&header);
        out
    }
    fn byte(len: u64, at: u64) -> u8 {
        if at < 44 {
            Self::header(len)[at as usize]
        } else {
            Self::period()[((at - 44) % 40) as usize]
        }
    }
    /// Bytes `at..end` of a `len`-byte file into `out`.
    fn fill(len: u64, at: u64, end: u64, out: &mut Vec<u8>) {
        let mut at = at;
        if at < 44 {
            let header = Self::header(len);
            let stop = end.min(44);
            out.extend_from_slice(&header[at as usize..stop as usize]);
            at = stop;
        }
        let period = Self::period();
        while at < end {
            let offset = ((at - 44) % 40) as usize;
            let take = (40 - offset).min((end - at) as usize);
            out.extend_from_slice(&period[offset..offset + take]);
            at += take as u64;
        }
    }
    /// The SHA-256 of the whole file, computed in passes of one chunk.
    fn digest(len: u64) -> [u8; 32] {
        let mut hasher = Sha256::new();
        let mut chunk = Vec::with_capacity(65_536);
        let mut at = 0;
        while at < len {
            chunk.clear();
            let end = (at + 65_536).min(len);
            Self::fill(len, at, end, &mut chunk);
            hasher.update(&chunk);
            at = end;
        }
        let mut out = [0; 32];
        out.copy_from_slice(&hasher.finalize());
        out
    }
}
impl AsyncRead for Wav {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.fail_at.is_some_and(|at| self.at >= at) {
            return Poll::Ready(Err(io::Error::other("connection reset")));
        }
        let end = (self.at + buffer.remaining().min(65_536) as u64).min(self.len);
        let mut bytes = Vec::with_capacity((end - self.at) as usize);
        Self::fill(self.len, self.at, end, &mut bytes);
        buffer.put_slice(&bytes);
        self.at = end;
        Poll::Ready(Ok(()))
    }
}

/// The SHA-256 of everything `reader` yields, held one chunk at a time.
async fn digest_of(reader: &mut (impl AsyncRead + Unpin + ?Sized)) -> io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut chunk = vec![0; 65_536];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    let mut out = [0; 32];
    out.copy_from_slice(&hasher.finalize());
    Ok(out)
}

/// Fixture scanner, not a production adapter: it hashes what it reads and
/// calls it clean.
struct Hashing(std::sync::Arc<std::sync::OnceLock<[u8; 32]>>);
impl Scanner for Hashing {
    fn name(&self) -> &str {
        "fixture-hashing"
    }
    fn version(&self) -> String {
        "1.0 (walkthrough)".into()
    }
    fn scan<'a>(
        &'a self,
        file: &'a mut (dyn AsyncRead + Send + Unpin),
        _facts: ScanFacts<'a>,
    ) -> ScanFuture<'a> {
        Box::pin(async move {
            match digest_of(file).await {
                Ok(digest) => {
                    let _ = self.0.set(digest);
                    Verdict::Clean
                }
                Err(_) => Verdict::Unavailable,
            }
        })
    }
}

fn subject(kind: &'static str) -> AttachmentSubject<'static> {
    AttachmentSubject { kind, id: "1" }
}
fn stream<R>(name: &str, reader: R, sha256: Option<[u8; 32]>) -> StreamUpload<R> {
    StreamUpload {
        filename: name.into(),
        reader,
        sha256,
    }
}
fn internal<T>(_: T) -> bilibi_database::Error {
    bilibi_database::Error::Internal
}
async fn count(client: &Client, sql: &str) -> DbResult<i64> {
    Ok(client.query_one(sql, &[]).await?.get(0))
}
/// The process's peak resident memory so far (Linux `VmHWM`), in bytes.
fn peak_memory() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("VmHWM:"))
                .and_then(|value| {
                    value
                        .trim()
                        .trim_end_matches("kB")
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
        })
        .map_or(0, |kib| kib * 1024)
}
fn check(failed: &mut Vec<String>, label: &str, ok: bool) {
    println!("{}: {label}", if ok { "ok" } else { "FAILED" });
    if !ok {
        failed.push(label.to_owned());
    }
}

#[tokio::main]
async fn main() -> DbResult<()> {
    if std::env::var("BILIBI_DISPOSABLE_MEDIA_DEMO").as_deref() != Ok("yes") {
        return Err(bilibi_database::Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let root =
        std::env::var("BILIBI_MEDIA_DEMO_ROOT").map_err(|_| bilibi_database::Error::Invalid)?;
    let pool = bilibi_database_pool::pool(
        &std::env::var("DATABASE_URL").map_err(|_| bilibi_database::Error::Invalid)?,
    )?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    client.batch_execute("CREATE TABLE IF NOT EXISTS walkthrough_recordings(id text NOT NULL, tenant_id bigint NOT NULL, open boolean NOT NULL, denied text[] NOT NULL DEFAULT '{}', PRIMARY KEY(id, tenant_id))").await?;
    client.batch_execute("INSERT INTO walkthrough_recordings(id,tenant_id,open) VALUES('1',1,true),('1',2,true) ON CONFLICT (id,tenant_id) DO UPDATE SET open=excluded.open, denied='{}'").await?;
    if std::env::args().nth(1).as_deref() == Some("serve") {
        let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://127.0.0.1:3000".into());
        let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".into());
        let listener = tokio::net::TcpListener::bind(&bind)
            .await
            .map_err(internal)?;
        println!("Bilibi (with the fixture recording owner) at {origin}");
        let app = bilibi_web::App::new(&pool, &origin)?;
        return axum::serve(listener, bilibi_web::staff_router(app))
            .await
            .map_err(internal);
    }
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    let mut services = Services::default();
    services.provide(
        "bootstrap.independent",
        std::sync::Arc::new(pool.independent()),
    )?;
    services.provide(
        "bootstrap.background",
        std::sync::Arc::new(pool.background()),
    )?;
    services.provide(
        "bootstrap.composition",
        std::sync::Arc::new(bilibi_web::composition()),
    )?;
    services.install(&modules)?;
    let media = services.get::<Media>("base/media.store")?;
    let settings = services.get::<Settings>("base/settings.store")?;
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let actor = authentication
        .authenticate(&**client, 1, 1, "walkthrough".into())
        .await?; // Ada Manager, tenant 1
    let peer = authentication
        .authenticate(&**client, 1, 2, "walkthrough".into())
        .await?; // Lee Viewer, same tenant
    let other = authentication
        .authenticate(&**client, 2, 5, "walkthrough".into())
        .await?; // tenant 2

    // Operator setup. Production never appoints an operator implicitly.
    client.execute("INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING", &[]).await?;
    std::fs::create_dir_all(&root).map_err(internal)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).map_err(internal)?;
    for (key, value) in [
        ("media.disks", json!({"local": root})),
        ("media.attachment_disk", json!("local")),
    ] {
        let mut tx = boundary
            .begin(
                &mut client,
                actor.mutation_context("media.walkthrough.configure"),
            )
            .await?;
        settings
            .put(&mut tx, &actor, Target::Global, key, value)
            .await?;
        tx.commit().await?;
    }
    let files = || {
        let mut found = 0;
        let mut stack = vec![std::path::PathBuf::from(&root).join("tenants")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                    Ok(_) => found += 1,
                    Err(_) => {}
                }
            }
        }
        found
    };
    let mut failed = Vec::new();

    println!("== a 200 MiB recording streamed to disk, never held in memory");
    let digest = Wav::digest(RECORDING_BYTES);
    let before = peak_memory();
    let started = std::time::Instant::now();
    let recording = media
        .upload_attachment_stream(
            db,
            &actor,
            subject(RECORDING),
            stream(
                "call-2026-12-07.wav",
                Wav::new(RECORDING_BYTES),
                Some(digest),
            ),
            Rules::default(),
        )
        .await;
    let grown = peak_memory().saturating_sub(before);
    let recording = match recording {
        Ok(recording) => recording,
        Err(error) => {
            println!("FAILED: the recording was refused: {error}");
            return Err(bilibi_database::Error::Invalid);
        }
    };
    println!(
        "stored {} as {:?}, {:?} bytes, {:?}, in {:.1}s; peak memory grew {} KiB",
        recording.public_id,
        recording.mime_type,
        recording.file_size,
        recording.state,
        started.elapsed().as_secs_f64(),
        grown / 1024
    );
    check(
        &mut failed,
        "detected as audio/x-wav from its bytes",
        recording.mime_type.as_deref() == Some("audio/x-wav"),
    );
    check(
        &mut failed,
        "every byte stored",
        recording.file_size == Some(RECORDING_BYTES as i64),
    );
    check(
        &mut failed,
        "peak memory grew by under 48 MiB while 200 MiB streamed",
        before > 0 && grown < MEMORY_BUDGET,
    );
    let key: String = client
        .query_one("SELECT s.storage_key FROM base_media_attachments a JOIN base_media_assets s ON s.id=a.media_asset_id WHERE a.public_id=$1", &[&recording.public_id])
        .await?
        .get(0);
    let on_disk = std::fs::metadata(format!("{root}/{key}")).map_err(internal)?;
    check(
        &mut failed,
        "on disk under tenants/1/attachments/ with mode 600 and the full length",
        key.starts_with("tenants/1/attachments/")
            && on_disk.permissions().mode() & 0o777 == 0o600
            && on_disk.len() == RECORDING_BYTES,
    );

    println!("== streamed refusals leave no file behind");
    let kept = files();
    let refusals: Vec<(&str, Result<_, _>)> = vec![
        (
            "audio to a subject that does not accept it",
            media
                .upload_attachment_stream(
                    db,
                    &actor,
                    subject(MEMO),
                    stream("call.wav", Wav::new(4096), None),
                    Rules::default(),
                )
                .await,
        ),
        (
            "one byte over the owner's 1 MiB ceiling",
            media
                .upload_attachment_stream(
                    db,
                    &actor,
                    subject(RECORDING),
                    stream("call.wav", Wav::new(1024 * 1024 + 1), None),
                    Rules {
                        max_bytes: Some(1024 * 1024),
                        allowed_mime_types: None,
                    },
                )
                .await,
        ),
        (
            "8 MiB past the libmagic prefix, over a 7.5 MiB ceiling",
            media
                .upload_attachment_stream(
                    db,
                    &actor,
                    subject(RECORDING),
                    stream("call.wav", Wav::new(8 * 1024 * 1024), None),
                    Rules {
                        max_bytes: Some(7 * 1024 * 1024 + 512 * 1024),
                        allowed_mime_types: None,
                    },
                )
                .await,
        ),
        (
            "a SHA-256 the bytes do not match",
            media
                .upload_attachment_stream(
                    db,
                    &actor,
                    subject(RECORDING),
                    stream("call.wav", Wav::new(9 * 1024 * 1024), Some([7; 32])),
                    Rules::default(),
                )
                .await,
        ),
        (
            "active content (HTML)",
            media
                .upload_attachment_stream(
                    db,
                    &actor,
                    subject(RECORDING),
                    stream(
                        "page.wav",
                        &b"<!DOCTYPE html><html><script>alert(1)</script></html>"[..],
                        None,
                    ),
                    Rules::default(),
                )
                .await,
        ),
        (
            "an empty file",
            media
                .upload_attachment_stream(
                    db,
                    &actor,
                    subject(RECORDING),
                    stream("empty.wav", &b""[..], None),
                    Rules::default(),
                )
                .await,
        ),
    ]
    .into_iter()
    .map(|(label, result)| (label, result.map(|attachment| attachment.public_id)))
    .collect();
    for (label, result) in &refusals {
        match result {
            Ok(id) => check(
                &mut failed,
                &format!("{label} is refused (stored {id})"),
                false,
            ),
            Err(error) => println!("refused: {label} — {error}"),
        }
    }
    let broken = media
        .upload_attachment_stream(
            db,
            &actor,
            subject(RECORDING),
            stream(
                "call.wav",
                Wav {
                    fail_at: Some(9 * 1024 * 1024),
                    ..Wav::new(20 * 1024 * 1024)
                },
                None,
            ),
            Rules::default(),
        )
        .await;
    println!(
        "a reader that fails after 9 MiB: {}",
        broken.as_ref().map_or_else(
            |error| format!("refused — {error}"),
            |a| a.public_id.clone()
        )
    );
    check(&mut failed, "a failing reader is refused", broken.is_err());
    check(
        &mut failed,
        "no refused stream left a file on disk",
        files() == kept,
    );
    let foreign = media
        .upload_attachment_stream(
            db,
            &other,
            AttachmentSubject {
                kind: RECORDING,
                id: "1",
            },
            stream("theirs.wav", Wav::new(4096), None),
            Rules::default(),
        )
        .await;
    check(
        &mut failed,
        "another tenant stores to its own recording 1",
        foreign.is_ok(),
    );
    check(
        &mut failed,
        "another tenant cannot open tenant 1's recording",
        matches!(
            media
                .open_attachment(db, &other, &recording.public_id)
                .await,
            Err(bilibi_media::Error::NotFound)
        ),
    );

    println!("== Range values: what is served whole");
    for (value, expected) in [
        ("bytes=0-1023", Some(ByteRange::Between(0, 1023))),
        ("bytes=1024-", Some(ByteRange::From(1024))),
        ("bytes=-500", Some(ByteRange::Suffix(500))),
        ("BYTES = 5-9", Some(ByteRange::Between(5, 9))),
        ("bytes=5-9", Some(ByteRange::Between(5, 9))),
        ("bytes=9-5", None),
        ("bytes=0-1,4-5", None),
        ("items=0-1", None),
        ("bytes=-", None),
        ("bytes=+1-2", None),
        ("bytes=99999999999999999999-", None),
        ("bytes=0-99999999999999999999", None),
        (
            "bytes=18446744073709551615-",
            Some(ByteRange::From(u64::MAX)),
        ),
    ] {
        let parsed = ByteRange::parse(value);
        check(
            &mut failed,
            &format!("{value:?} parses as {parsed:?}"),
            parsed == expected,
        );
    }

    println!("== ranged playback by Lee, audited once per window");
    let downloads = format!(
        "SELECT count(*) FROM base_audit_actions WHERE tenant_id=1 AND event='media.attachment.downloaded' AND payload->>'attachment'='{}'",
        recording.public_id
    );
    let refusals_sql = format!(
        "SELECT count(*) FROM base_audit_actions WHERE tenant_id=1 AND event='media.attachment.download_refused' AND payload->>'attachment'='{}'",
        recording.public_id
    );
    let start = count(&client, &downloads).await?;
    let size = RECORDING_BYTES;
    for (range, part, first) in [
        (
            ByteRange::Between(0, 1023),
            Part::Range {
                first: 0,
                last: 1023,
                size,
            },
            0,
        ),
        (
            ByteRange::From(size - 10),
            Part::Range {
                first: size - 10,
                last: size - 1,
                size,
            },
            size - 10,
        ),
        (
            ByteRange::Suffix(100),
            Part::Range {
                first: size - 100,
                last: size - 1,
                size,
            },
            size - 100,
        ),
        (
            ByteRange::Between(100_000_000, u64::MAX),
            Part::Range {
                first: 100_000_000,
                last: size - 1,
                size,
            },
            100_000_000,
        ),
        (
            ByteRange::Suffix(u64::MAX),
            Part::Range {
                first: 0,
                last: size - 1,
                size,
            },
            0,
        ),
    ] {
        let opened = media
            .open_attachment_range(db, &peer, &recording.public_id, Some(range))
            .await;
        let Ok(file) = opened else {
            check(&mut failed, &format!("{range:?} opens"), false);
            continue;
        };
        let got = file.part;
        let len = file.len;
        // Check the first 4 KiB the reader yields against the source.
        let mut head = Vec::new();
        file.into_reader()
            .take(4096)
            .read_to_end(&mut head)
            .await
            .map_err(internal)?;
        let same = head
            .iter()
            .enumerate()
            .all(|(i, b)| *b == Wav::byte(size, first + i as u64));
        check(
            &mut failed,
            &format!("{range:?} yields {got:?}, {len} bytes, the source's bytes"),
            got == part && same,
        );
    }
    let ranged = count(&client, &downloads).await? - start;
    check(
        &mut failed,
        &format!("five ranged reads by one reader recorded once ({ranged})"),
        ranged == 1,
    );
    let range_payload: Option<String> = client
        .query_one(
            &format!("SELECT payload->>'range' FROM base_audit_actions WHERE tenant_id=1 AND event='media.attachment.downloaded' AND payload->>'attachment'='{}' ORDER BY id DESC LIMIT 1", recording.public_id),
            &[],
        )
        .await?
        .get(0);
    check(
        &mut failed,
        &format!("the record names the first range read ({range_payload:?})"),
        range_payload.as_deref() == Some(&format!("0-1023/{size}")),
    );
    let past = media
        .open_attachment_range(db, &peer, &recording.public_id, Some(ByteRange::From(size)))
        .await
        .map(|file| (file.part, file.len));
    check(
        &mut failed,
        &format!("a range from the end cannot be satisfied: {past:?}"),
        matches!(past, Ok((Part::Unsatisfiable { size: s }, 0)) if s == size),
    );
    let empty_suffix = media
        .open_attachment_range(db, &peer, &recording.public_id, Some(ByteRange::Suffix(0)))
        .await
        .map(|file| file.part);
    check(
        &mut failed,
        "an empty suffix cannot be satisfied",
        matches!(empty_suffix, Ok(Part::Unsatisfiable { .. })),
    );
    // The window lives in the database, so every server process shares it:
    // one row for this reader and file, and once it is older than ten
    // minutes the next range is recorded again.
    let windows = client
        .execute(
            "UPDATE base_media_playback_windows SET recorded_at = now() - interval '11 minutes' WHERE attachment_public_id=$1",
            &[&recording.public_id],
        )
        .await?;
    check(
        &mut failed,
        &format!("the window is one database row for the reader and file ({windows})"),
        windows == 1,
    );
    let before_again = count(&client, &downloads).await?;
    // Demonstration only: a trigger refusing the download's audit row stands
    // in for any failure between the window claim and its record.
    client.batch_execute("CREATE OR REPLACE FUNCTION walkthrough_refuse_download() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.event='media.attachment.downloaded' THEN RAISE EXCEPTION 'walkthrough: the download cannot be audited'; END IF; RETURN NEW; END $$; DROP TRIGGER IF EXISTS walkthrough_refuse_download ON base_audit_actions; CREATE TRIGGER walkthrough_refuse_download BEFORE INSERT ON base_audit_actions FOR EACH ROW EXECUTE FUNCTION walkthrough_refuse_download()").await?;
    let unrecorded = media
        .open_attachment_range(
            db,
            &peer,
            &recording.public_id,
            Some(ByteRange::Between(0, 9)),
        )
        .await
        .map(|file| file.part);
    client.batch_execute("DROP TRIGGER walkthrough_refuse_download ON base_audit_actions; DROP FUNCTION walkthrough_refuse_download()").await?;
    check(
        &mut failed,
        "a range whose record fails delivers nothing",
        unrecorded.is_err() && count(&client, &downloads).await? == before_again,
    );
    let again = media
        .open_attachment_range(
            db,
            &peer,
            &recording.public_id,
            Some(ByteRange::Between(0, 9)),
        )
        .await
        .map(|file| file.part);
    check(
        &mut failed,
        "a range after the window ended is recorded again, the failed one having claimed nothing",
        again.is_ok() && count(&client, &downloads).await? - before_again == 1,
    );
    let whole = media
        .open_attachment(db, &peer, &recording.public_id)
        .await
        .map(|file| {
            let download = file.delivery(true);
            (file.part, file.len, file.player_delivery(), download)
        });
    let after_whole = count(&client, &downloads).await? - start;
    match &whole {
        Ok((part, len, delivery, download)) => {
            println!(
                "whole: {part:?} {len} bytes, content-type {}, {:?}",
                delivery.content_type, delivery.headers
            );
            let header = |name: &str| {
                delivery
                    .headers
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.as_str())
            };
            check(
                &mut failed,
                "to a media element a private recording plays inline as audio/x-wav, still nosniff, sandboxed and never stored",
                *part == Part::Whole
                    && *len == size
                    && delivery.content_type == "audio/x-wav"
                    && header("content-disposition") == Some("inline")
                    && header("x-content-type-options") == Some("nosniff")
                    && header("content-security-policy") == Some("default-src 'none'; sandbox")
                    && header("cache-control") == Some("private, no-store"),
            );
            check(
                &mut failed,
                "to anything else it still downloads as application/octet-stream",
                download.content_type == "application/octet-stream"
                    && download.headers[0].1.starts_with("attachment;"),
            );
        }
        Err(error) => check(&mut failed, &format!("whole open: {error}"), false),
    }
    check(
        &mut failed,
        "a whole download is always recorded; unsatisfiable ranges never are",
        after_whole == 3,
    );
    let other_reader = media
        .open_attachment_range(
            db,
            &actor,
            &recording.public_id,
            Some(ByteRange::Between(0, 1)),
        )
        .await;
    check(
        &mut failed,
        "another reader's first range is recorded for them",
        other_reader.is_ok() && count(&client, &downloads).await? - start == 4,
    );
    drop(other_reader);

    println!("== a refused owner gets nothing, ranged or not");
    client
        .execute(
            "UPDATE walkthrough_recordings SET denied='{download}' WHERE id='1' AND tenant_id=1",
            &[],
        )
        .await?;
    let delivered = count(&client, &downloads).await?;
    let refused_before = count(&client, &refusals_sql).await?;
    for range in [
        None,
        Some(ByteRange::Between(0, 1023)),
        Some(ByteRange::From(size)),
    ] {
        let result = media
            .open_attachment_range(db, &peer, &recording.public_id, range)
            .await
            .map(|file| file.len);
        check(
            &mut failed,
            &format!(
                "{range:?} while the owner refuses: {}",
                result
                    .as_ref()
                    .map_or_else(|error| error.to_string(), |len| format!("{len} bytes"))
            ),
            matches!(
                result,
                Err(bilibi_media::Error::Database(
                    bilibi_database::Error::Forbidden
                ))
            ),
        );
    }
    check(
        &mut failed,
        "each refusal is recorded and nothing was delivered",
        count(&client, &refusals_sql).await? - refused_before == 3
            && count(&client, &downloads).await? == delivered,
    );
    client
        .execute(
            "UPDATE walkthrough_recordings SET denied='{}' WHERE id='1' AND tenant_id=1",
            &[],
        )
        .await?;

    let mut tx = boundary
        .begin(&mut client, actor.mutation_context("walkthrough.submit"))
        .await?;
    let submitted = media
        .submit_attachments(
            &mut tx,
            &actor,
            subject(RECORDING),
            &[recording.public_id.as_str()],
        )
        .await;
    tx.commit().await?;
    check(&mut failed, "the recording is submitted", submitted.is_ok());

    println!("== a stored recording is read and scanned as a stream, whatever the limits");
    for key in ["media.max_bytes", "media.stream_max_bytes"] {
        let mut tx = boundary
            .begin(
                &mut client,
                actor.mutation_context("media.walkthrough.limit"),
            )
            .await?;
        settings
            .put(&mut tx, &actor, Target::Global, key, json!(16))
            .await?;
        tx.commit().await?;
    }
    let expected = Wav::digest(size);
    let before = peak_memory();
    let read = match media.open_attachment(db, &peer, &recording.public_id).await {
        Ok(file) => digest_of(&mut file.into_reader()).await.ok(),
        Err(_) => None,
    };
    let grown = peak_memory().saturating_sub(before);
    check(
        &mut failed,
        &format!(
            "all 200 MiB read back with both limits at 16 bytes; peak memory grew {} KiB",
            grown / 1024
        ),
        read == Some(expected) && grown < MEMORY_BUDGET,
    );

    let scanned = std::sync::Arc::new(std::sync::OnceLock::new());
    media.bind_scanner(std::sync::Arc::new(Hashing(scanned.clone())))?;
    let asset: i64 = client
        .query_one(
            "SELECT media_asset_id FROM base_media_attachments WHERE public_id=$1",
            &[&recording.public_id],
        )
        .await?
        .get(0);
    let admin = authentication
        .authenticate(&**client, 1, 6, "walkthrough".into())
        .await?; // quarantine manager
    let before = peak_memory();
    let mut tx = boundary
        .begin(
            &mut client,
            admin.mutation_context("base.media.quarantine.rescan"),
        )
        .await?;
    media
        .rescan(&mut tx, &admin, asset)
        .await
        .map_err(internal)?;
    tx.commit().await?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let executor = Executor::from_services(&services, &pool, Config::default())?;
    let running = tokio::spawn(executor.run(stopped));
    let mut state = String::new();
    for _ in 0..600 {
        state = client
            .query_one(
                "SELECT scan_state FROM base_media_assets WHERE id=$1",
                &[&asset],
            )
            .await?
            .get(0);
        if state != "pending" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let grown = peak_memory().saturating_sub(before);
    let _ = stop.send(true);
    let _ = running.await;
    check(
        &mut failed,
        &format!(
            "the scanner read all 200 MiB and found it {state}; peak memory grew {} KiB",
            grown / 1024
        ),
        state == "clean" && scanned.get() == Some(&expected) && grown < MEMORY_BUDGET,
    );
    for key in ["media.max_bytes", "media.stream_max_bytes"] {
        let mut tx = boundary
            .begin(
                &mut client,
                actor.mutation_context("media.walkthrough.limit"),
            )
            .await?;
        settings
            .delete(&mut tx, &actor, Target::Global, key)
            .await?;
        tx.commit().await?;
    }

    println!("== for the running app");
    println!("recording={}", recording.public_id);
    println!(
        "play {}/media/attachments/{} signed in as manager@example.test or viewer@example.test",
        std::env::var("APP_ORIGIN").unwrap_or_else(|_| "<APP_ORIGIN>".into()),
        recording.public_id
    );
    if failed.is_empty() {
        println!("every proof passed");
        Ok(())
    } else {
        println!("{} proof(s) failed: {failed:?}", failed.len());
        Err(bilibi_database::Error::Invalid)
    }
}
