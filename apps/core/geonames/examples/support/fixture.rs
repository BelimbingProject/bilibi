//! A local GeoNames stand-in for the importer walkthroughs: serves the
//! checked-in `sample/` payloads with ETags (archives zipped on the fly, as
//! GeoNames ships them) under `/dump/{name}` and `/zip/{name}`, and can be
//! told to answer every request with one status instead. Not an example
//! itself; each walkthrough includes it with `#[path]`.
use axum::{
    extract::{Path as UrlPath, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
};

const SAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/sample");

#[derive(Clone, Default)]
pub struct Pause {
    pub entered: Arc<tokio::sync::Notify>,
    pub release: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
pub struct Fixture {
    pub files: HashMap<String, Vec<u8>>,
    /// Answer every request with this status instead of a file.
    pub status: Option<u16>,
    /// One-shot pause gate taken by the next HTTP request before replying.
    pub pause: Option<Pause>,
    pub requests: usize,
}
pub type Shared = Arc<Mutex<Fixture>>;

fn etag(body: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    format!("\"{:016x}\"", hasher.finish())
}

async fn serve(
    State(fixture): State<Shared>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    let pause = {
        let mut fixture = fixture.lock().unwrap();
        fixture.requests += 1;
        fixture.pause.take()
    };
    if let Some(pause) = pause {
        let released = pause.release.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        pause.entered.notify_one();
        released.await;
    }
    let fixture = fixture.lock().unwrap();
    if let Some(status) = fixture.status {
        return StatusCode::from_u16(status).unwrap().into_response();
    }
    let Some(body) = fixture.files.get(&name).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let tag = etag(&body);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(tag.as_str())
    {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, tag)]).into_response();
    }
    ([(header::ETAG, tag)], body).into_response()
}

pub fn zip(entry: &str, body: &[u8]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer.start_file(entry, options).unwrap();
    writer.write_all(body).unwrap();
    writer.finish().unwrap().into_inner()
}

pub fn sample(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(SAMPLE).join(name)).unwrap()
}

/// The three default datasets plus Malaysia's postcodes, as GeoNames serves
/// them.
pub fn sample_files() -> HashMap<String, Vec<u8>> {
    HashMap::from([
        ("countryInfo.txt".into(), sample("countryInfo.txt")),
        (
            "admin1CodesASCII.txt".into(),
            sample("admin1CodesASCII.txt"),
        ),
        (
            "cities15000.zip".into(),
            zip("cities15000.txt", &sample("cities15000.txt")),
        ),
        ("MY.zip".into(), zip("MY.txt", &sample("MY.txt"))),
    ])
}

/// Starts the fixture on a free local port; returns it and the shared state.
pub async fn start() -> std::io::Result<(u16, Shared)> {
    let fixture: Shared = Arc::new(Mutex::new(Fixture {
        files: sample_files(),
        ..Fixture::default()
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let app = Router::new()
        .route("/dump/{name}", get(serve))
        .route("/zip/{name}", get(serve))
        .with_state(fixture.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((port, fixture))
}

pub fn walkthrough_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
}

pub async fn while_cached_read_waits<T>(
    path: &Path,
    import: impl std::future::Future<Output = T>,
    probe: impl std::future::Future<Output = bilibi_database::Result<()>>,
) -> bilibi_database::Result<T> {
    use bilibi_database::Error;

    let mut open = CachedReadPause::start(path)
        .await
        .map_err(|_| Error::Internal)?;
    let mut import = std::pin::pin!(import);
    tokio::select! {
        result = open.wait_for_reader() => result.map_err(|_| Error::Internal)?,
        _ = &mut import => panic!("cached import finished before opening the leased file"),
    }

    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, hold) = std::sync::mpsc::channel::<()>();
    let blocking_worker = tokio::task::spawn_blocking(move || {
        let _ = entered.send(());
        let _ = hold.recv();
    });
    open.release().await.map_err(|_| Error::Internal)?;
    tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)?;
    tokio::select! {
        biased;
        _ = &mut import => panic!("cached import completed without waiting for a file read"),
        result = probe => result?,
    }
    drop(release);
    blocking_worker.await.map_err(|_| Error::Internal)?;
    tokio::time::timeout(std::time::Duration::from_secs(10), import)
        .await
        .map_err(|_| Error::Internal)
}

struct CachedReadPause {
    child: tokio::process::Child,
    output: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
}

impl CachedReadPause {
    async fn start(path: &Path) -> std::io::Result<Self> {
        use tokio::io::AsyncBufReadExt;
        let mut child = tokio::process::Command::new("python3")
            .arg("-u")
            .arg("-c")
            .arg(
                r#"
import fcntl, signal, sys
with open(sys.argv[1], "r+b") as payload:
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGIO})
    fcntl.fcntl(payload, fcntl.F_SETLEASE, fcntl.F_WRLCK)
    print("ready")
    signal.sigwait({signal.SIGIO})
    print("reader waiting")
    sys.stdin.read(1)
"#,
            )
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let mut pause = Self { child, output };
        pause.wait_for("ready").await?;
        Ok(pause)
    }

    async fn wait_for_reader(&mut self) -> std::io::Result<()> {
        self.wait_for("reader waiting").await
    }

    async fn release(mut self) -> std::io::Result<()> {
        drop(self.child.stdin.take());
        if self.child.wait().await?.success() {
            Ok(())
        } else {
            Err(std::io::Error::other("cached-file lease process failed"))
        }
    }

    async fn wait_for(&mut self, message: &str) -> std::io::Result<()> {
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), self.output.next_line())
            .await??;
        if line.as_deref() == Some(message) {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "cached-file lease expected {message}, got {line:?}"
            )))
        }
    }
}

/// A process-private cache directory under the system temporary directory.
pub fn cache_dir(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("bilibi-geonames-{label}-{}", std::process::id()))
}

/// What the cache holds for one file.
pub fn describe_cache(dir: &Path, file: &str) {
    let path = dir.join(file);
    let size = std::fs::metadata(&path).map(|m| m.len()).ok();
    let etag = std::fs::read_to_string(path.with_file_name(format!("{file}.etag"))).ok();
    println!("  cache {file}: size {size:?}, etag {etag:?}");
}

pub async fn decision_count(
    db: &bilibi_database::Db,
    allowed: bool,
) -> bilibi_database::Result<i64> {
    Ok(db.get().await?.query_one(
        "SELECT count(*) FROM authz_decision_log WHERE tenant_id=1 AND user_id=4 AND capability=$1 AND allowed=$2",
        &[&bilibi_geonames::UPDATE, &allowed],
    ).await?.get(0))
}
