//! Download-and-import of the GeoNames reference datasets.
//!
//! Datasets run in dependency order (countries, Admin1, cities), then the
//! opted-in countries' postcodes, each atomic on its own; the first failure
//! stops the run and earlier targets stay committed. A cache lock serializes
//! attempts for each target. Downloads and new extractions stay private until
//! the database commits the import.
//!
//! Postcodes are opt-in per country (`--postcodes MY,SG`): their size varies
//! from a few rows to millions, so nothing imports them unasked.
use crate::{
    download::{self, DownloadFailure, DownloadStatus, Request},
    importer::{self, ImportFailure, ImporterError},
    normalize_iso, UPDATE,
};
use bilibi_database::Db;
use bilibi_integration::Integration;
use bilibi_tenancy::Scope;
use std::{
    fmt,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

/// The registry service id of the importer.
pub const IMPORT_SERVICE: &str = "core/geonames.import";
/// GeoNames' dump directory. A mirror with the same layout may replace it.
pub const DEFAULT_BASE_URL: &str = "https://download.geonames.org/export/dump";
/// GeoNames' postal-code directory: one `<CC>.zip` per country.
pub const DEFAULT_POSTCODES_URL: &str = "https://download.geonames.org/export/zip";
/// An extracted entry larger than this is refused (the real cities file is
/// a few MiB).
const MAX_EXTRACTED_BYTES: u64 = 2 << 30;

pub const USAGE: &str = "usage: bilibi-web geonames-import [--datasets countries,admin1,cities] [--postcodes MY,SG] [--cache-dir DIR] [--base-url URL] [--postcodes-url URL] [--force]";

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Dataset {
    Countries,
    Admin1,
    Cities,
}
impl Dataset {
    /// Import order: Admin1 and cities name their country.
    pub const ALL: [Dataset; 3] = [Self::Countries, Self::Admin1, Self::Cities];
    pub fn key(self) -> &'static str {
        match self {
            Self::Countries => "countries",
            Self::Admin1 => "admin1",
            Self::Cities => "cities",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.key() == value.trim())
    }
    /// The upstream file name and, for an archive, the entry to import.
    fn file(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::Countries => ("countryInfo.txt", None),
            Self::Admin1 => ("admin1CodesASCII.txt", None),
            Self::Cities => ("cities15000.zip", Some("cities15000.txt")),
        }
    }
}
impl fmt::Display for Dataset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

/// One atomic unit of a run: a global dataset or one country's postcodes.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Target {
    Dataset(Dataset),
    /// Postcodes of the country with this ISO code.
    Postcodes(String),
}
impl Target {
    /// The upstream file name and, for an archive, the entry to import.
    fn file(&self) -> (String, Option<String>) {
        match self {
            Self::Dataset(dataset) => {
                let (file, entry) = dataset.file();
                (file.to_string(), entry.map(str::to_string))
            }
            Self::Postcodes(iso) => (format!("{iso}.zip"), Some(format!("{iso}.txt"))),
        }
    }
    fn url(&self, options: &ImportOptions, filename: &str) -> String {
        let base = match self {
            Self::Dataset(_) => &options.base_url,
            Self::Postcodes(_) => &options.postcodes_url,
        };
        format!("{}/{filename}", base.trim_end_matches('/'))
    }
}
impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dataset(dataset) => dataset.fmt(f),
            Self::Postcodes(iso) => write!(f, "postcodes {iso}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImportOptions {
    pub datasets: Vec<Dataset>,
    /// Countries whose postcodes to import, as ISO codes; none by default.
    pub postcodes: Vec<String>,
    /// Durable download cache; see `default_cache_dir`.
    pub cache_dir: PathBuf,
    pub base_url: String,
    pub postcodes_url: String,
    /// Re-download ignoring the cache, and never fall back to it.
    pub force: bool,
    /// How long an ETag-less cached file is trusted without a request.
    pub ttl_days: u64,
    /// The whole-download timeout.
    pub timeout: Duration,
}
impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            datasets: Dataset::ALL.to_vec(),
            postcodes: Vec::new(),
            cache_dir: default_cache_dir(),
            base_url: DEFAULT_BASE_URL.into(),
            postcodes_url: DEFAULT_POSTCODES_URL.into(),
            force: false,
            ttl_days: 7,
            timeout: Duration::from_secs(300),
        }
    }
}
impl ImportOptions {
    /// Parses the `geonames-import` command's arguments.
    pub fn from_args(args: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(flag) = args.next() {
            let mut value = || {
                args.next()
                    .filter(|value| !value.starts_with("--"))
                    .ok_or(format!("{flag} needs a value"))
            };
            match flag.as_str() {
                "--datasets" => {
                    let mut datasets = Vec::new();
                    for name in value()?.split(',').filter(|name| !name.trim().is_empty()) {
                        let dataset = Dataset::parse(name)
                            .ok_or(ImportError::InvalidDataset(name.into()).to_string())?;
                        if !datasets.contains(&dataset) {
                            datasets.push(dataset);
                        }
                    }
                    options.datasets = datasets;
                }
                "--postcodes" => {
                    let mut postcodes = Vec::new();
                    for code in value()?.split(',').filter(|code| !code.trim().is_empty()) {
                        let iso = normalize_iso(code)
                            .ok_or(ImportError::InvalidCountryIso(code.into()).to_string())?;
                        if !postcodes.contains(&iso) {
                            postcodes.push(iso);
                        }
                    }
                    postcodes.sort();
                    options.postcodes = postcodes;
                }
                "--cache-dir" => options.cache_dir = PathBuf::from(value()?),
                "--base-url" => options.base_url = value()?.trim_end_matches('/').to_string(),
                "--postcodes-url" => {
                    options.postcodes_url = value()?.trim_end_matches('/').to_string()
                }
                "--force" => options.force = true,
                other => return Err(format!("unexpected argument {other}")),
            }
        }
        Ok(options)
    }
}

/// `GEONAMES_CACHE_DIR`, else `bilibi/geonames` under the system temporary
/// directory. Use a durable directory in production so ETags survive.
pub fn default_cache_dir() -> PathBuf {
    std::env::var_os("GEONAMES_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("bilibi").join("geonames"))
}

#[derive(Clone, Debug)]
pub struct DatasetReport {
    pub target: Target,
    pub imported: u64,
    pub skipped: u64,
    pub download: DownloadStatus,
    /// The cache file's age when the import read a cached payload.
    pub cached_at: Option<SystemTime>,
}
impl DatasetReport {
    pub fn cached(&self) -> bool {
        !matches!(self.download, DownloadStatus::Fetched(_))
    }
}
impl fmt::Display for DatasetReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = match &self.download {
            DownloadStatus::Fetched(_) => "fresh download".to_string(),
            DownloadStatus::NotModified => "cached download; server confirmed current".into(),
            DownloadStatus::Fresh => "cached download; within the cache lifetime".into(),
            DownloadStatus::Fallback(cause) => {
                let age = self
                    .cached_at
                    .and_then(|at| SystemTime::now().duration_since(at).ok())
                    .map_or("unknown age".into(), |age| {
                        format!("{} min old", age.as_secs() / 60)
                    });
                format!("cached download kept after a failed download ({cause:?}); cache {age}")
            }
        };
        write!(
            f,
            "{}: imported {}, skipped {} ({source})",
            self.target, self.imported, self.skipped
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("unknown dataset {0:?}; use countries, admin1 or cities")]
    InvalidDataset(String),
    #[error("invalid country code {0:?}; use two-letter ISO codes such as MY,SG")]
    InvalidCountryIso(String),
    #[error("{0} download failed: {1}")]
    Download(Target, DownloadFailure),
    #[error("{0} extraction failed: {1}")]
    Extract(Target, String),
    #[error("{0} import failed: {1}")]
    Import(Target, ImportFailure),
    #[error(transparent)]
    Access(#[from] bilibi_database::Error),
}

pub struct ReferenceImport {
    integration: Arc<Integration>,
}
impl ReferenceImport {
    pub fn new(integration: Arc<Integration>) -> Self {
        Self { integration }
    }

    /// The operator command's import: no signed-in actor. Downloads are
    /// recorded as system exchanges (installation-wide data, no tenant).
    /// Datasets run first, in dependency order, then each opted-in
    /// country's postcodes.
    pub async fn run(
        &self,
        db: &mut Db,
        options: &ImportOptions,
    ) -> Result<Vec<DatasetReport>, ImportError> {
        self.run_with(db, None, options).await
    }

    /// A screen's import: the actor must hold `admin.geonames.update` (a
    /// platform capability) before each target downloads and again inside each
    /// target's write transaction.
    pub async fn run_as(
        &self,
        db: &mut Db,
        scope: &Scope,
        options: &ImportOptions,
    ) -> Result<Vec<DatasetReport>, ImportError> {
        self.run_with(db, Some(scope), options).await
    }

    async fn run_with(
        &self,
        db: &mut Db,
        scope: Option<&Scope>,
        options: &ImportOptions,
    ) -> Result<Vec<DatasetReport>, ImportError> {
        let datasets = Dataset::ALL
            .into_iter()
            .filter(|dataset| options.datasets.contains(dataset))
            .map(Target::Dataset);
        let postcodes = options.postcodes.iter().cloned().map(Target::Postcodes);
        let mut reports = Vec::new();
        for target in datasets.chain(postcodes) {
            reports.push(self.download_and_import(db, scope, target, options).await?);
        }
        if reports.is_empty() {
            self.preflight(db, scope).await?;
        }
        Ok(reports)
    }

    /// One target of a screen's import, checked like `run_as`. A screen that
    /// imports several countries' postcodes calls this once per country, so
    /// it can say which one is running and keep the finished ones when a
    /// later one fails. `options.datasets` and `options.postcodes` are not
    /// read; the target names what runs.
    pub async fn import_as(
        &self,
        db: &mut Db,
        scope: &Scope,
        target: Target,
        options: &ImportOptions,
    ) -> Result<DatasetReport, ImportError> {
        self.download_and_import(db, Some(scope), target, options)
            .await
    }

    async fn preflight(&self, db: &mut Db, scope: Option<&Scope>) -> Result<(), ImportError> {
        let result = if let Some(scope) = scope {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            bilibi_authz::authorize_key(&**client, scope, UPDATE).await
        } else {
            Ok(())
        };
        db.release();
        Ok(result?)
    }

    async fn download_and_import(
        &self,
        db: &mut Db,
        scope: Option<&Scope>,
        target: Target,
        options: &ImportOptions,
    ) -> Result<DatasetReport, ImportError> {
        self.preflight(db, scope).await?;
        let target = match target {
            Target::Postcodes(iso) => {
                Target::Postcodes(normalize_iso(&iso).ok_or(ImportError::InvalidCountryIso(iso))?)
            }
            target => target,
        };
        let (filename, entry) = target.file();
        let destination = options.cache_dir.join(&filename);
        let cache_error = |error: std::io::Error| {
            ImportError::Download(target.clone(), DownloadFailure::Io(error.to_string()))
        };
        tokio::fs::create_dir_all(&options.cache_dir)
            .await
            .map_err(cache_error)?;
        let lock = lock_cache(&destination).await.map_err(cache_error)?;
        let staging = Staging::create(&destination).await.map_err(cache_error)?;
        let url = target.url(options, &filename);
        let candidate = staging.0.join(filename);
        let downloaded = download::download(
            &self.integration,
            Request {
                url: &url,
                destination: &destination,
                force: options.force,
                ttl_days: options.ttl_days,
                timeout: options.timeout,
            },
            &candidate,
        )
        .await
        .map_err(|error| ImportError::Download(target.clone(), error))?;

        let fetched = !downloaded.cached();
        let archive = if fetched { &candidate } else { &destination };
        let extracted = entry.as_ref().map(|entry| options.cache_dir.join(entry));
        let staged_entry = match (entry, extracted.as_deref()) {
            (Some(entry), Some(extracted)) if fetched || !is_file(extracted).await => {
                let staged = staging.0.join(&entry);
                extract(archive, entry, &staged)
                    .await
                    .map_err(|error| ImportError::Extract(target.clone(), error))?;
                Some(staged)
            }
            _ => None,
        };
        let path = staged_entry
            .as_deref()
            .or(extracted.as_deref())
            .unwrap_or(archive);

        let result = match &target {
            Target::Dataset(Dataset::Countries) => importer::countries(db, scope, path).await,
            Target::Dataset(Dataset::Admin1) => importer::admin1(db, scope, path).await,
            Target::Dataset(Dataset::Cities) => importer::cities(db, scope, path).await,
            Target::Postcodes(iso) => importer::postcodes(db, scope, iso, path).await,
        };
        db.release();
        let counts = result.map_err(|error| match error {
            ImporterError::Import(failure) => ImportError::Import(target.clone(), failure),
            ImporterError::Access(error) => ImportError::Access(error),
        })?;

        let published = tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let _staging = staging;
            publish_cache(
                fetched.then_some(candidate.as_path()),
                &destination,
                staged_entry.as_deref().zip(extracted.as_deref()),
            )
        })
        .await
        .map_err(std::io::Error::other)
        .and_then(|result| result);
        if let Err(error) = published {
            eprintln!(
                "{target} import committed, but the GeoNames cache could not be saved: {error}"
            );
        }
        Ok(DatasetReport {
            target,
            imported: counts.imported,
            skipped: counts.skipped,
            download: downloaded.status,
            cached_at: downloaded.cached_at,
        })
    }
}

async fn is_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
}

async fn lock_cache(destination: &Path) -> std::io::Result<std::fs::File> {
    let path = download::sibling(destination, ".lock");
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.lock()?;
        Ok(file)
    })
    .await
    .map_err(std::io::Error::other)?
}

struct Staging(PathBuf);

impl Staging {
    async fn create(destination: &Path) -> std::io::Result<Self> {
        let path = download::sibling(destination, &format!(".import-{}", download::unique()));
        tokio::fs::create_dir(&path).await?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn publish_cache(
    candidate: Option<&Path>,
    destination: &Path,
    extracted: Option<(&Path, &Path)>,
) -> std::io::Result<()> {
    let etag = download::etag_path(destination);
    if let Some(candidate) = candidate {
        let pending_etag = download::sibling(candidate, ".etag-pending");
        std::fs::File::create(&pending_etag)?;
        std::fs::rename(pending_etag, &etag)?;
        if let Some((_, path)) = extracted {
            remove_cached_file(path)?;
        }
        std::fs::rename(candidate, destination)?;
    }
    if let Some((staged, path)) = extracted {
        std::fs::rename(staged, path)?;
    }
    if let Some(candidate) = candidate {
        let candidate_etag = download::etag_path(candidate);
        if candidate_etag.is_file() {
            std::fs::rename(candidate_etag, etag)?;
        } else {
            remove_cached_file(&etag)?;
        }
    }
    Ok(())
}

fn remove_cached_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

async fn extract(archive: &Path, entry: String, target: &Path) -> Result<(), String> {
    let (archive, target) = (archive.to_path_buf(), target.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&archive).map_err(|error| error.to_string())?;
        let mut zip = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
        let source = zip.by_name(&entry).map_err(|error| error.to_string())?;
        let mut output = std::fs::File::create(target).map_err(|error| error.to_string())?;
        let copied = std::io::copy(&mut source.take(MAX_EXTRACTED_BYTES + 1), &mut output)
            .map_err(|error| error.to_string())?;
        if copied > MAX_EXTRACTED_BYTES {
            return Err(format!("{entry} is too large"));
        }
        output.flush().map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| "extraction task failed".to_string())?
}
