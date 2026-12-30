//! GitHub as a source of setup releases. The server reads one repository the
//! owner named. It does not give GitHub a way into the server.
//!
//! The release-trust record pins the repository name and immutable number;
//! the refresh interval is a setting (`lib.rs`). The server GitHub App
//! (`app.rs`) mints a fresh read token for each use, so no person's login or
//! hand-made token is kept here. Listings are cached on disk so a
//! live page does not call GitHub on every refresh. Downloads go through
//! `base/integration` and drop the token when GitHub redirects to the file
//! host (`redirect.rs`).
mod app;
mod settings;
mod tools;

use crate::{release_proof, transport, Software, SoftwareError, SoftwareResult};
use bilibi_database::Result;
use bilibi_integration::{Call, Failure, Origin, Outgoing, RedirectPolicy, Reply};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use tokio_postgres::GenericClient;

pub const REFRESH_MINUTES: &str = "software.github_refresh_minutes";
pub const DEFAULT_REFRESH_MINUTES: i64 = 15;

const API: &str = "https://api.github.com";
const API_VERSION: &str = "2022-11-28";
const ACCEPT: &str = "application/vnd.github+json";
const USER_AGENT: &str = "bilibi";
const SYSTEM: &str = "github";
const LISTING_TIMEOUT: Duration = Duration::from_secs(30);
const LISTING_BYTES: u64 = 2 << 20;
/// Hosts that may receive a release-asset download after GitHub redirects.
/// The API token is removed when the host is no longer `api.github.com`.
const DOWNLOAD_HOSTS: &[&str] = &[
    "api.github.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

static MEMORY: Mutex<Option<Value>> = Mutex::new(None);

/// `owner/name`, the shape GitHub uses in a repository address.
pub fn parse_repository(raw: &str) -> std::result::Result<(String, String), String> {
    let raw = raw.trim();
    let Some((owner, name)) = raw.split_once('/') else {
        return Err("Enter the repository as owner/name, like your-company/my-bilibi.".into());
    };
    if raw.matches('/').count() != 1 || !github_owner(owner) || !github_name(name) {
        return Err("Enter the repository as owner/name, like your-company/my-bilibi. Do not paste a file address.".into());
    }
    Ok((owner.to_owned(), name.to_owned()))
}
fn github_owner(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=39).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        && !value.starts_with('-')
        && !value.ends_with('-')
}
fn github_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=100).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.'))
        && !value.starts_with('.')
        && !value.ends_with('.')
}
/// The Rust target this process was built for, when it is one the setup
/// archives are named with.
pub fn this_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        _ => None,
    }
}
pub fn describe_target(target: &str) -> &'static str {
    match target {
        "x86_64-unknown-linux-gnu" => "Linux x86-64",
        "aarch64-unknown-linux-gnu" => "Linux ARM 64-bit",
        _ => "this kind of computer",
    }
}

struct Saved {
    repository: Option<String>,
    repository_id: Option<i64>,
    refresh_minutes: i64,
    /// This server's GitHub App client ID, when it has one.
    app: Option<String>,
}

pub(crate) struct ListingLookup {
    pub listing: Value,
    pub fresh_attempt: bool,
    pub diagnostic: Option<String>,
}

struct LookupError {
    message: String,
    diagnostic: String,
}

impl Software {
    /// Read only the GitHub refresh-interval setting from PostgreSQL so
    /// callers can release the unit's connection before disk and network work.
    pub(crate) async fn github_refresh_minutes(
        &self,
        client: &(impl GenericClient + Sync),
    ) -> Result<i64> {
        Ok(self
            .settings
            .get_global(client, REFRESH_MINUTES)
            .await?
            .as_i64()
            .filter(|minutes| (1..=1440).contains(minutes))
            .unwrap_or(DEFAULT_REFRESH_MINUTES))
    }

    /// The cached GitHub release list, refreshed when it is older than
    /// `refresh_minutes` or when `force` is set. Runs with no database
    /// connection held: token minting, cache I/O and paginated requests never
    /// occupy a pooled slot (ADR 38).
    pub(crate) async fn github_listing_prepared(
        &self,
        scope: Option<&Scope>,
        refresh_minutes: i64,
        force: bool,
        prerelease: bool,
        policy: &release_proof::Policy,
    ) -> ListingLookup {
        let app = if scope.is_some() {
            app::load_async(self.paths.clone())
                .await
                .ok()
                .flatten()
                .map(|app| app.client_id)
        } else {
            None
        };
        let saved = Saved {
            repository: Some(policy.repository.clone()),
            repository_id: Some(policy.repository_id),
            refresh_minutes,
            app,
        };
        let repository = &policy.repository;
        let nightly = policy.minimum_tag.starts_with("nightly-");
        let notes_channel = if nightly { "nightly" } else { "stable" };
        let Some(target) = this_target() else {
            return ListingLookup {
                listing: json!({
                    "available": false,
                    "repository": repository,
                    "app": saved.app,
                    "refresh_minutes": saved.refresh_minutes,
                    "message": "This server is not a Linux x86-64 or ARM 64-bit computer, so it cannot choose a GitHub setup file.",
                }),
                fresh_attempt: false,
                diagnostic: None,
            };
        };
        let cache_path = self
            .paths
            .as_ref()
            .map(|paths| paths.dir.join("data").join("github-listing.json"));
        if !force {
            if let Some(cached) = read_cache_async(cache_path.clone(), repository).await {
                if limited(&cached)
                    || ((cached["latest_notes"].get(notes_channel).is_some()
                        || cached["attempt_at"].is_string())
                        && fresh(&cached, saved.refresh_minutes))
                {
                    return ListingLookup {
                        listing: present(&cached, &saved, target, prerelease, policy),
                        fresh_attempt: false,
                        diagnostic: None,
                    };
                }
            }
        } else if let Some(cached) = read_cache_async(cache_path.clone(), repository).await {
            if limited(&cached) {
                return ListingLookup {
                    listing: present(&cached, &saved, target, prerelease, policy),
                    fresh_attempt: false,
                    diagnostic: None,
                };
            }
        }
        let token = match scope {
            Some(scope) => self.github_token(scope, repository).await,
            None => Ok(None),
        };
        let fetched = match token {
            Ok(token) => {
                fetch_listing(
                    &self.integration,
                    scope.map_or(Origin::System, Origin::User),
                    repository,
                    token.as_deref(),
                    target,
                    cache_path.clone(),
                    notes_channel,
                )
                .await
            }
            Err(message) => Err(LookupError {
                message,
                diagnostic: "GitHub App token minting failed".into(),
            }),
        };
        let (cached, diagnostic) = match fetched {
            Ok(outcome) => outcome,
            Err(error) => {
                // Remember the failed attempt so every page render does not
                // ask a GitHub that just refused or did not answer. Refresh
                // still asks again.
                let mut kept = read_cache_async(cache_path.clone(), repository)
                    .await
                    .unwrap_or_else(
                        || json!({"available": false, "repository": repository, "releases": []}),
                    );
                kept["attempt_at"] = json!(jiff::Timestamp::now().to_string());
                kept["message"] = json!(error.message);
                write_cache_async(cache_path, kept.clone()).await;
                return ListingLookup {
                    listing: present(&kept, &saved, target, prerelease, policy),
                    fresh_attempt: true,
                    diagnostic: Some(error.diagnostic),
                };
            }
        };
        ListingLookup {
            listing: present(&cached, &saved, target, prerelease, policy),
            fresh_attempt: true,
            diagnostic,
        }
    }

    /// A fresh read token for one use of `repository`, minted by this server's
    /// GitHub App when the repository is private. Public repositories use
    /// anonymous access. Servers never use a person's login or hand-made token.
    pub(crate) async fn github_token(
        &self,
        scope: &Scope,
        repository: &str,
    ) -> std::result::Result<Option<String>, String> {
        let Some(app) = app::load_async(self.paths.clone()).await? else {
            return Ok(None);
        };
        match app::mint(&self.integration, scope, &app, repository).await {
            Ok(token) => Ok(Some(token)),
            Err(refusal) => Err(refusal.sentence()),
        }
    }
}

pub(crate) use tools::download as download_server_tools;

/// The identity an install review binds, and the download checks again.
#[derive(Clone, Debug)]
pub(crate) struct Pin {
    pub repository: String,
    pub repository_id: i64,
    pub release_id: i64,
    pub asset_id: i64,
    pub tag: String,
    pub target: String,
    pub digest: String,
    pub name: String,
    pub bytes: u64,
    pub prerelease: bool,
    pub setup_commit: Option<String>,
    pub proof_asset_id: Option<i64>,
    pub proof_name: Option<String>,
    pub proof_digest: Option<String>,
    pub proof_bytes: Option<u64>,
}
impl Pin {
    pub(crate) fn from_request(source: &Value) -> std::result::Result<Self, String> {
        let repository = source["repository"]
            .as_str()
            .ok_or("the request names no GitHub repository")?
            .to_owned();
        parse_repository(&repository).map_err(|_| {
            "the request names a GitHub repository this server cannot call".to_owned()
        })?;
        let digest = normalize_digest(source["digest"].as_str().unwrap_or(""))
            .ok_or("the request has no check code for the GitHub file")?;
        Ok(Self {
            repository,
            repository_id: source["repository_id"]
                .as_i64()
                .ok_or("the request names no GitHub repository number")?,
            release_id: source["release_id"]
                .as_i64()
                .ok_or("the request names no GitHub release")?,
            asset_id: source["asset_id"]
                .as_i64()
                .ok_or("the request names no GitHub file")?,
            tag: source["tag"]
                .as_str()
                .ok_or("the request names no setup tag")?
                .to_owned(),
            target: source["target"]
                .as_str()
                .ok_or("the request names no target")?
                .to_owned(),
            digest,
            name: source["name"]
                .as_str()
                .unwrap_or("the setup file")
                .to_owned(),
            bytes: source["bytes"].as_u64().unwrap_or(0),
            prerelease: source["prerelease"].as_bool().unwrap_or(false),
            setup_commit: source["setup_commit"].as_str().map(str::to_owned),
            proof_asset_id: source["proof_asset_id"].as_i64(),
            proof_name: source["proof_name"].as_str().map(str::to_owned),
            proof_digest: source["proof_digest"].as_str().and_then(normalize_digest),
            proof_bytes: source["proof_bytes"].as_u64(),
        })
    }
}

/// Read the setup tag's commit only for a Staging comparison. A missing
/// answer leaves the comparison unknown and never blocks installation.
pub(crate) async fn setup_commit(software: &Software, scope: &Scope, pin: &Pin) -> Option<String> {
    let token = software.github_token(scope, &pin.repository).await.ok()?;
    let mut url = url::Url::parse(&format!("{API}/repos/{}/commits", pin.repository)).ok()?;
    url.path_segments_mut()
        .ok()?
        .push(&format!("refs/tags/{}", pin.tag));
    let commit = get_json(
        &software.integration,
        Origin::User(scope),
        url.as_str(),
        token.as_deref(),
        "commits.get",
    )
    .await
    .ok()?;
    commit["sha"]
        .as_str()
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|sha| sha.to_ascii_lowercase())
}

/// Read the release GitHub has now and refuse when it is not the reviewed file.
pub(crate) async fn recheck(
    software: &Software,
    scope: &Scope,
    pin: &Pin,
    token: Option<&str>,
) -> std::result::Result<Value, String> {
    let repo = fetch_repo(
        &software.integration,
        Origin::User(scope),
        &pin.repository,
        token,
    )
    .await
    .map_err(|error| format!("Could not check the GitHub repository: {}", error.message))?;
    if repo.0 != pin.repository_id {
        return Err(format!(
            "GitHub repository {} is number {} now, not {}. Nothing was downloaded. Accept the repository again, then review the release.",
            pin.repository, repo.0, pin.repository_id
        ));
    }
    let release = get_json(
        &software.integration,
        Origin::User(scope),
        &format!("{API}/repos/{}/releases/{}", pin.repository, pin.release_id),
        token,
        "releases.get",
    )
    .await
    .map_err(|message| format!("Could not check the GitHub release: {message}"))?;
    if release["id"].as_i64() != Some(pin.release_id) {
        return Err("GitHub returned a different release from the one that was reviewed. Nothing was downloaded. Review the release again.".into());
    }
    if release["tag_name"].as_str() != Some(pin.tag.as_str()) {
        return Err(format!(
            "GitHub release {} is tagged {}, not {}. Nothing was downloaded. Review the release again.",
            pin.release_id,
            release["tag_name"].as_str().unwrap_or("without a tag"),
            pin.tag
        ));
    }
    if release["draft"].as_bool() == Some(true) {
        return Err("That GitHub release is still a draft. Publish it, or choose a release that is not a draft.".into());
    }
    let asset = release["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|asset| asset["id"].as_i64() == Some(pin.asset_id))
        .cloned()
        .ok_or_else(|| format!("GitHub release {} no longer has the file that was reviewed. Nothing was downloaded. Review the release again.", pin.tag))?;
    let digest = normalize_digest(asset["digest"].as_str().unwrap_or("")).ok_or_else(|| {
        format!(
            "GitHub has no check code for {} now. Nothing was downloaded.",
            pin.name
        )
    })?;
    if digest != pin.digest {
        return Err(format!(
            "The GitHub file {} changed after it was reviewed (its check code no longer matches). Nothing was downloaded. Review the release again.",
            pin.name
        ));
    }
    if let Some(proof_id) = pin.proof_asset_id {
        let proof = release["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|asset| asset["id"].as_i64() == Some(proof_id))
            .ok_or_else(|| format!("GitHub release {} no longer has the operator proof that was reviewed. Nothing was downloaded.", pin.tag))?;
        let proof_digest =
            normalize_digest(proof["digest"].as_str().unwrap_or("")).ok_or_else(|| {
                "GitHub has no check code for the operator proof now. Nothing was downloaded."
                    .to_owned()
            })?;
        if pin.proof_digest.as_deref() != Some(proof_digest.as_str()) {
            return Err("The operator proof changed after it was reviewed. Nothing was downloaded. Review the release again.".into());
        }
    }
    Ok(release)
}

pub(crate) fn asset_request(repository: &str, asset_id: i64, token: Option<&str>) -> Outgoing {
    let mut outgoing = Outgoing::get(format!(
        "{API}/repos/{repository}/releases/assets/{asset_id}"
    ))
    .header("accept", "application/octet-stream")
    .header("user-agent", USER_AGENT)
    .header("x-github-api-version", API_VERSION)
    .redirects(RedirectPolicy {
        max_hops: 3,
        allowed_hosts: DOWNLOAD_HOSTS,
    });
    if let Some(token) = token {
        outgoing = outgoing.header("authorization", format!("Bearer {token}"));
    }
    outgoing
}

fn present(
    cache: &Value,
    saved: &Saved,
    target: &str,
    prerelease: bool,
    policy: &release_proof::Policy,
) -> Value {
    let nightly = policy.minimum_tag.starts_with("nightly-");
    let notes_channel = if nightly { "nightly" } else { "stable" };
    let proof_required = policy.requires_operator_proof();
    let repository = cache["repository"].as_str().unwrap_or("");
    let live_id = cache["repository_id"].as_i64();
    let accepted = saved.repository.as_deref() == Some(repository)
        && saved.repository_id.is_some()
        && (live_id.is_none() || saved.repository_id == live_id);
    let identity_changed = saved.repository_id.is_some()
        && live_id.is_some()
        && saved.repository.as_deref() == Some(repository)
        && saved.repository_id != live_id;
    let mut releases: Vec<Value> = cache["releases"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|row| {
            (nightly || prerelease || row["prerelease"].as_bool() != Some(true))
                && row["tag"]
                    .as_str()
                    .is_some_and(|tag| policy.check_tag(tag).is_ok())
        })
        .collect();
    releases.retain(|row| row["target"].as_str() == Some(target));
    let mut message = cache["message"].as_str().unwrap_or("").to_owned();
    if proof_required {
        let before = releases.len();
        releases.retain(|row| {
            row["proof_asset_id"].as_i64().is_some() && row["proof_digest"].as_str().is_some()
        });
        if before > 0 && releases.is_empty() && message.is_empty() {
            message = "No matching .proof.json assets found, so publish each operator proof beside the exact archive.".into();
        }
    } else {
        for row in &mut releases {
            if let Some(fields) = row.as_object_mut() {
                for key in [
                    "proof_asset_id",
                    "proof_name",
                    "proof_digest",
                    "proof_bytes",
                ] {
                    fields.remove(key);
                }
            }
        }
    }
    if identity_changed {
        message = format!(
            "GitHub ID for {repository} is {}, not pinned {}. Installation is refused until the installation owner reviews Release trust with fresh 2FA.",
            live_id.unwrap_or(0),
            saved.repository_id.unwrap_or(0)
        );
    } else if !accepted && live_id.is_some() {
        message = format!(
            "GitHub ID for {repository} is {}, which does not match Release trust, so installation is refused.",
            live_id.unwrap_or(0)
        );
    } else if releases.is_empty() && message.is_empty() {
        message = if nightly || prerelease {
            format!(
                "No setup file for {} is published in {repository}.",
                describe_target(target)
            )
        } else {
            format!(
                "No stable setup file for {} is published in {repository}. Choose Show pre-releases if the file is marked as a pre-release.",
                describe_target(target)
            )
        };
    }
    json!({
        "latest": if nightly { &cache["latest_nightly"] } else { &cache["latest"] },
        "latest_notes": cache["latest_notes"][notes_channel],
        "complete": cache["complete"],
        "available": cache["available"].as_bool().unwrap_or(false),
        "repository": repository,
        "repository_id": live_id,
        "remembered_id": saved.repository_id,
        "accepted": accepted,
        "identity_changed": identity_changed,
        "target": target,
        "prerelease": prerelease,
        "fetched_at": cache["fetched_at"],
        "stale": cache["latest_notes"].get(notes_channel).is_none() || cache["attempt_at"].is_string() || cache["stale"].as_bool().unwrap_or(false),
        "app": saved.app,
        "refresh_minutes": saved.refresh_minutes,
        "limited_until": cache["limited_until"],
        "message": if message.is_empty() { Value::Null } else { json!(message) },
        "proof_required": proof_required,
        "releases": releases,
    })
}

/// Whether the last look at GitHub, answered or not, is newer than `minutes`.
fn fresh(cache: &Value, minutes: i64) -> bool {
    let newest = ["fetched_at", "attempt_at"]
        .iter()
        .filter_map(|key| cache[*key].as_str())
        .filter_map(|text| text.parse::<jiff::Timestamp>().ok())
        .map(|at| at.as_second())
        .max();
    newest.is_some_and(|at| jiff::Timestamp::now().as_second() - at < minutes.saturating_mul(60))
}
fn limited(cache: &Value) -> bool {
    let Some(until) = cache["limited_until"].as_str() else {
        return false;
    };
    let Ok(until) = until.parse::<jiff::Timestamp>() else {
        return false;
    };
    jiff::Timestamp::now() < until
}

/// The saved list: the file in the instance's `data/` folder (the one place
/// the program may write besides `incoming/`), else the copy in memory.
fn read_cache(path: Option<&Path>, repository: &str) -> Option<Value> {
    let from_file = path.and_then(|path| {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    });
    let mut value = from_file.or_else(|| MEMORY.lock().ok().and_then(|guard| guard.clone()))?;
    if value["repository"].as_str() != Some(repository) {
        return None;
    }
    for row in value["releases"].as_array_mut().into_iter().flatten() {
        if let Some(fields) = row.as_object_mut() {
            fields.remove("notes");
        }
    }
    Some(value)
}
fn write_cache(path: Option<&Path>, value: &Value) {
    if let Ok(mut guard) = MEMORY.lock() {
        *guard = Some(value.clone());
    }
    let Some(path) = path else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(value) {
        let _ = fs::write(path, bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
    }
}

async fn read_cache_async(path: Option<PathBuf>, repository: &str) -> Option<Value> {
    let repository = repository.to_owned();
    tokio::task::spawn_blocking(move || read_cache(path.as_deref(), &repository))
        .await
        .ok()
        .flatten()
}
async fn write_cache_async(path: Option<PathBuf>, value: Value) {
    let _ = tokio::task::spawn_blocking(move || write_cache(path.as_deref(), &value)).await;
}

async fn fetch_listing(
    integration: &bilibi_integration::Integration,
    origin: Origin<'_>,
    repository: &str,
    token: Option<&str>,
    target: &str,
    cache_path: Option<PathBuf>,
    notes_channel: &str,
) -> std::result::Result<(Value, Option<String>), LookupError> {
    let (id, private) = fetch_repo(integration, origin, repository, token).await?;
    let previous = read_cache_async(cache_path.clone(), repository).await;
    let etag = previous
        .as_ref()
        .filter(|cache| {
            cache["latest_notes"].get(notes_channel).is_some()
                && cache["complete"] == true
                && cache["repository_id"] == id
        })
        .and_then(|cache| cache["etag"].as_str())
        .map(str::to_owned);
    let url = format!("{API}/repos/{repository}/releases?per_page=30");
    let first = get_raw(
        integration,
        origin,
        &url,
        token,
        etag.as_deref(),
        "releases.list",
    )
    .await?;
    if first.status == 304 {
        let mut cache = previous.unwrap_or_else(|| json!({}));
        cache["fetched_at"] = json!(jiff::Timestamp::now().to_string());
        cache["repository_id"] = json!(id);
        if let Some(fields) = cache.as_object_mut() {
            for stale in ["message", "attempt_at", "limited_until"] {
                fields.remove(stale);
            }
        }
        apply_rate(&mut cache, &first);
        write_cache_async(cache_path, cache.clone()).await;
        return Ok((cache, None));
    }
    if !(200..300).contains(&first.status) {
        return Err(LookupError {
            message: github_status(repository, first.status, token.is_some(), &first),
            diagnostic: status_diagnostic("release list", first.status, &first),
        });
    }
    let mut body = json_body(&first.body).map_err(|message| LookupError {
        message,
        diagnostic: "release list invalid JSON".into(),
    })?;
    let releases = body.as_array_mut().ok_or_else(|| LookupError {
        message: "GitHub returned an unreadable release list.".to_owned(),
        diagnostic: "release list invalid JSON".into(),
    })?;
    let mut next = next_link(&header_text(&first, "link").unwrap_or_default());
    let single_page = next.is_none();
    let mut last = None;
    let mut pages = 1;
    let mut page_error = None;
    let mut incomplete_cause = None;
    // Keep the same rate-limit reserve. A partial listing is useful in Details,
    // but cannot establish which version to announce.
    let named_pages = format!("{API}/repos/{repository}/releases?");
    let numbered_pages = format!("{API}/repositories/{id}/releases?");
    while let Some(url) = next.as_deref() {
        if !url
            .get(..named_pages.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&named_pages))
            && !url.starts_with(&numbered_pages)
        {
            incomplete_cause = Some("incomplete listing: unexpected next page".to_owned());
            break;
        }
        if pages >= 10 {
            incomplete_cause = Some("incomplete listing: page limit reached".to_owned());
            break;
        }
        if rate_headers_remaining(last.as_ref().unwrap_or(&first)) <= 10 {
            incomplete_cause = Some("incomplete listing: rate limit reserve".to_owned());
            break;
        }
        let page = match get_raw(integration, origin, url, token, None, "releases.list").await {
            Ok(page) => page,
            Err(error) => {
                incomplete_cause = Some(format!("incomplete listing: {}", error.diagnostic));
                page_error = Some(error.message);
                break;
            }
        };
        if page.status != 200 {
            incomplete_cause = Some(format!(
                "incomplete listing: {}",
                status_diagnostic("release list", page.status, &page)
            ));
            page_error = Some(github_status(
                repository,
                page.status,
                token.is_some(),
                &page,
            ));
            last = Some(page);
            break;
        }
        let Ok(Value::Array(mut more)) = json_body(&page.body) else {
            incomplete_cause = Some("incomplete listing: release list invalid JSON".to_owned());
            page_error = Some("GitHub returned an unreadable release list.".to_owned());
            last = Some(page);
            break;
        };
        releases.append(&mut more);
        let following = next_link(&header_text(&page, "link").unwrap_or_default());
        if following == next {
            incomplete_cause = Some("incomplete listing: repeated next page".to_owned());
            break;
        }
        next = following;
        pages += 1;
        last = Some(page);
    }
    let rated = last.as_ref().unwrap_or(&first);
    let latest = super::update::latest(releases, "app-v0.0.0");
    let latest_nightly = super::update::latest(releases, "nightly-0001-01-01");
    let selected = if notes_channel == "nightly" {
        latest_nightly
    } else {
        latest
    };
    let releases = releases
        .iter()
        .filter(|release| release["draft"].as_bool() != Some(true))
        .filter_map(|release| release_rows(release, target))
        .flatten()
        .collect::<Vec<_>>();
    let mut cache = json!({
        "available": true,
        "repository": repository,
        "repository_id": id,
        "private": private,
        "etag": if single_page {header_text(&first, "etag")} else {None},
        "complete":next.is_none(),
        "message":page_error,
        "latest":latest.and_then(|release| release["tag_name"].as_str()),
        "latest_nightly":latest_nightly.and_then(|release| release["tag_name"].as_str()),
        "latest_notes":{
            (notes_channel):selected.and_then(|release| release["body"].as_str()),
        },
        "fetched_at": jiff::Timestamp::now().to_string(),
        "releases": releases,
    });
    apply_rate(&mut cache, rated);
    write_cache_async(cache_path, cache.clone()).await;
    Ok((cache, incomplete_cause))
}

fn release_rows(release: &Value, target: &str) -> Option<Vec<Value>> {
    let tag = release["tag_name"].as_str()?.to_owned();
    let release_id = release["id"].as_i64()?;
    let prerelease = release["prerelease"].as_bool().unwrap_or(false);
    let published_at = release["published_at"].as_str().unwrap_or("").to_owned();
    let assets = release["assets"].as_array()?;
    let rows = assets
        .iter()
        .filter_map(|asset| {
            let name = asset["name"].as_str()?;
            let proof_name = format!("{name}.proof.json");
            let proof = assets.iter().find(|candidate| {
                candidate["name"].as_str() == Some(proof_name.as_str())
                    && candidate["state"]
                        .as_str()
                        .is_none_or(|state| state == "uploaded")
            });
            let mut row = asset_row(
                asset,
                proof,
                &tag,
                release_id,
                prerelease,
                &published_at,
                target,
            )?;
            row["version"] = json!(super::update::display_version(&tag));
            Some(row)
        })
        .collect::<Vec<_>>();
    Some(rows)
}
fn asset_row(
    asset: &Value,
    proof: Option<&Value>,
    tag: &str,
    release_id: i64,
    prerelease: bool,
    published_at: &str,
    target: &str,
) -> Option<Value> {
    if asset["state"]
        .as_str()
        .is_some_and(|state| state != "uploaded")
    {
        return None;
    }
    let name = asset["name"].as_str()?.to_owned();
    let (asset_tag, asset_target) = release_proof::setup_identity_of(&name)?;
    if asset_tag != tag || asset_target != target {
        return None;
    }
    let digest = normalize_digest(asset["digest"].as_str().unwrap_or(""))?;
    let proof_digest =
        proof.and_then(|proof| normalize_digest(proof["digest"].as_str().unwrap_or("")));
    Some(json!({
        "tag": tag,
        "release_id": release_id,
        "asset_id": asset["id"].as_i64()?,
        "name": name,
        "target": target,
        "digest": digest,
        "bytes": asset["size"].as_u64().unwrap_or(0),
        "prerelease": prerelease,
        "published_at": published_at,
        "proof_asset_id": proof.and_then(|proof| proof["id"].as_i64()),
        "proof_name": proof.and_then(|proof| proof["name"].as_str()),
        "proof_digest": proof_digest,
        "proof_bytes": proof.and_then(|proof| proof["size"].as_u64()),
    }))
}

async fn fetch_repo(
    integration: &bilibi_integration::Integration,
    origin: Origin<'_>,
    repository: &str,
    token: Option<&str>,
) -> std::result::Result<(i64, bool), LookupError> {
    let reply = get_raw(
        integration,
        origin,
        &format!("{API}/repos/{repository}"),
        token,
        None,
        "repos.get",
    )
    .await?;
    if reply.status != 200 {
        return Err(LookupError {
            message: github_status(repository, reply.status, token.is_some(), &reply),
            diagnostic: status_diagnostic("repository lookup", reply.status, &reply),
        });
    }
    let body = json_body(&reply.body).map_err(|message| LookupError {
        message,
        diagnostic: "repository lookup invalid JSON".into(),
    })?;
    let id = body["id"].as_i64().ok_or_else(|| LookupError {
        message: format!("GitHub answered for {repository}, but not with a repository number."),
        diagnostic: "repository lookup missing repository id".into(),
    })?;
    Ok((id, body["private"].as_bool().unwrap_or(false)))
}

async fn get_json(
    integration: &bilibi_integration::Integration,
    origin: Origin<'_>,
    url: &str,
    token: Option<&str>,
    operation: &str,
) -> std::result::Result<Value, String> {
    let reply = get_raw(integration, origin, url, token, None, operation)
        .await
        .map_err(|error| error.message)?;
    if reply.status != 200 {
        return Err(github_status(
            "GitHub",
            reply.status,
            token.is_some(),
            &reply,
        ));
    }
    json_body(&reply.body)
}

async fn get_raw(
    integration: &bilibi_integration::Integration,
    origin: Origin<'_>,
    url: &str,
    token: Option<&str>,
    etag: Option<&str>,
    operation: &str,
) -> std::result::Result<Reply, LookupError> {
    let mut outgoing = Outgoing::get(url)
        .header("accept", ACCEPT)
        .header("user-agent", USER_AGENT)
        .header("x-github-api-version", API_VERSION)
        .timeout(LISTING_TIMEOUT)
        .max_body_bytes(LISTING_BYTES)
        .no_redirects();
    if let Some(token) = token {
        outgoing = outgoing.header("authorization", format!("Bearer {token}"));
    }
    if let Some(etag) = etag {
        outgoing = outgoing.header("if-none-match", etag);
    }
    integration
        .send(
            origin,
            &Call {
                system: SYSTEM.into(),
                operation: operation.into(),
                ..Call::default()
            },
            outgoing,
        )
        .await
        .map_err(|failure| LookupError {
            diagnostic: failure_diagnostic(operation_label(operation), &failure),
            message: failure_sentence(failure),
        })
}

fn operation_label(operation: &str) -> &str {
    match operation {
        "repos.get" => "repository lookup",
        "releases.list" => "release list",
        "releases.get" => "release lookup",
        "commits.get" => "commit lookup",
        other => other,
    }
}
fn status_diagnostic(operation: &str, status: u16, reply: &Reply) -> String {
    if (status == 403 || status == 429)
        && (header_text(reply, "retry-after").is_some() || rate_headers_remaining(reply) == 0)
    {
        format!("{operation} HTTP {status}: rate limited")
    } else {
        format!("{operation} HTTP {status}")
    }
}
fn failure_diagnostic(operation: &str, failure: &Failure) -> String {
    match failure {
        Failure::Transport { class, status, .. } => match status {
            Some(code) => format!("{operation} {class}: HTTP {code}"),
            None => format!("{operation} {class}"),
        },
        Failure::Invalid => format!("{operation} invalid request"),
        Failure::Unrecorded => format!("{operation} unrecorded exchange"),
    }
}

fn json_body(bytes: &[u8]) -> std::result::Result<Value, String> {
    serde_json::from_slice(bytes)
        .map_err(|_| "GitHub answered, but not with a release list.".into())
}
fn header_text(reply: &Reply, name: &str) -> Option<String> {
    reply
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}
fn rate_headers_remaining(reply: &Reply) -> i64 {
    header_text(reply, "x-ratelimit-remaining")
        .and_then(|value| value.parse().ok())
        .unwrap_or(1)
}
fn apply_rate(cache: &mut Value, reply: &Reply) {
    let remaining = rate_headers_remaining(reply);
    let reset = header_text(reply, "x-ratelimit-reset").and_then(|value| value.parse::<i64>().ok());
    let retry = header_text(reply, "retry-after").and_then(|value| value.parse::<i64>().ok());
    if remaining == 0 || retry.is_some() {
        let until = retry
            .map(|seconds| jiff::Timestamp::now() + jiff::SignedDuration::from_secs(seconds))
            .or_else(|| reset.and_then(|seconds| jiff::Timestamp::from_second(seconds).ok()));
        if let Some(until) = until {
            cache["limited_until"] = json!(until.to_string());
            cache["message"] = json!(format!(
                "GitHub is rate-limiting requests until {until}, showing the saved list."
            ));
        }
    }
}
fn next_link(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let (url, rel) = part.split_once(';')?;
        rel.contains("rel=\"next\"").then(|| {
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
    })
}
fn json_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        .filter(|number| *number > 0)
}
fn normalize_digest(value: &str) -> Option<String> {
    let hex = value
        .strip_prefix("sha256:")
        .unwrap_or(value)
        .trim()
        .to_ascii_lowercase();
    (hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit())).then_some(hex)
}
/// The sentence for a download GitHub answered with something other than
/// the file. A rate limit looks like a refusal, so it is named as one.
/// `limits` holds the `retry-after`, `x-ratelimit-remaining` and
/// `x-ratelimit-reset` header values, when GitHub sent them.
pub(crate) fn download_refusal(
    status: u16,
    limits: [Option<&str>; 3],
    _authenticated: bool,
) -> String {
    let [retry_after, remaining, reset] = limits;
    if (status == 403 || status == 429) && (retry_after.is_some() || remaining == Some("0")) {
        let until = reset
            .and_then(|value| value.parse::<i64>().ok())
            .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok());
        return match until {
            Some(until) => format!(
                "GitHub is limiting requests from this server until {until}. Nothing was saved. Ask again after that time."
            ),
            None => "GitHub is limiting requests from this server. Nothing was saved. Ask again in a few minutes.".into(),
        };
    }
    match status {
        401 => "GitHub refused the server App's short-lived token. Check the App installation and key. Nothing was saved.".into(),
        403 | 404 => "GitHub would not send the file. Check that the server GitHub App is installed on the pinned repository with read access. Nothing was saved.".into(),
        status => format!("GitHub answered with status {status} instead of the file. Nothing was saved."),
    }
}
fn github_status(repository: &str, status: u16, _authenticated: bool, reply: &Reply) -> String {
    if status == 304 {
        return format!("{repository} has not changed.");
    }
    if status == 401 {
        return "GitHub refused the server App's short-lived token. Check the App installation and key.".into();
    }
    if status == 403 || status == 429 {
        if header_text(reply, "retry-after").is_some() || rate_headers_remaining(reply) == 0 {
            return "GitHub is limiting requests from this server. The last saved list is shown, when there is one. Try Refresh later.".into();
        }
        return format!(
            "GitHub refused the request for {repository}. Check that the server GitHub App is installed on the pinned repository with read access."
        );
    }
    if status == 404 {
        return format!(
            "GitHub has no repository {repository} that this server's App can read. Check the pinned name and App installation."
        );
    }
    if (300..400).contains(&status) {
        return "GitHub sent the request to another address. Nothing was read.".into();
    }
    format!("GitHub answered with status {status} for {repository}. Try again in a few minutes.")
}
fn failure_sentence(failure: Failure) -> String {
    match failure {
        Failure::Transport { class, .. } => match class {
            "timeout" => {
                "GitHub did not answer in time. The last saved list is shown, when there is one."
                    .into()
            }
            "connect" => {
                "GitHub could not be reached. The last saved list is shown, when there is one."
                    .into()
            }
            "redirect" => {
                "GitHub sent the request to an address this server does not call. Nothing was read."
                    .into()
            }
            "body_limit" => {
                "GitHub sent more than this server will read for a release list.".into()
            }
            other => format!("GitHub could not be read ({other}). Try again in a few minutes."),
        },
        Failure::Invalid => "The GitHub address could not be called.".into(),
        Failure::Unrecorded => {
            "GitHub may have answered, but the exchange could not be recorded. Try again.".into()
        }
    }
}

/// Find the reviewed asset in a listing the page or `base.software.releases` returned.
pub(crate) fn pin_from_listing(listing: &Value, input: &Value) -> SoftwareResult<Pin> {
    let asset_id = json_i64(&input["asset"]).ok_or_else(|| {
        SoftwareError::field(
            "asset",
            "Give the GitHub file number from base.software.releases.",
        )
    })?;
    if listing["accepted"].as_bool() != Some(true) {
        let message = listing["message"].as_str().unwrap_or(
            "Accept the GitHub repository on Software › Releases before installing from it.",
        );
        return Err(SoftwareError::field("asset", message));
    }
    if listing["identity_changed"].as_bool() == Some(true) {
        return Err(SoftwareError::field(
            "asset",
            listing["message"]
                .as_str()
                .unwrap_or("Accept the changed GitHub repository before installing."),
        ));
    }
    let row = listing["releases"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["asset_id"].as_i64() == Some(asset_id))
        .cloned()
        .ok_or_else(|| {
            SoftwareError::field(
                "asset",
                "That file is not in the current GitHub list. Refresh the list and choose a file for this server.",
            )
        })?;
    let digest = normalize_digest(input["digest"].as_str().unwrap_or("")).ok_or_else(|| {
        SoftwareError::field(
            "digest",
            "Give the check code from base.software.releases, 64 hex characters.",
        )
    })?;
    let listed = row["digest"].as_str().unwrap_or("");
    if digest != listed {
        return Err(SoftwareError::field(
            "digest",
            "The GitHub file's check code changed after you chose it. Refresh the list and review the release again.",
        ));
    }
    let repository_id = json_i64(&input["repository_id"]).ok_or_else(|| {
        SoftwareError::field(
            "repository_id",
            "Give the GitHub repository number from base.software.releases.",
        )
    })?;
    if listing["repository_id"].as_i64() != Some(repository_id) {
        return Err(SoftwareError::field(
            "repository_id",
            "That repository number is not the one GitHub reports now. Refresh the list and review the release again.",
        ));
    }
    let release_id = json_i64(&input["release_id"]).ok_or_else(|| {
        SoftwareError::field(
            "release_id",
            "Give the GitHub release number from base.software.releases.",
        )
    })?;
    if row["release_id"].as_i64() != Some(release_id) {
        return Err(SoftwareError::field(
            "release_id",
            "That release number does not match the file. Refresh the list and review the release again.",
        ));
    }
    let tag = input["tag"].as_str().unwrap_or("");
    if tag.is_empty() || row["tag"].as_str() != Some(tag) {
        return Err(SoftwareError::field(
            "tag",
            "That setup tag does not match the file. Refresh the list and review the release again.",
        ));
    }
    let target = input["target"].as_str().unwrap_or("");
    if row["target"].as_str() != Some(target) {
        return Err(SoftwareError::field(
            "target",
            &format!(
                "That file is not for {}. Choose the file for this server.",
                this_target().map(describe_target).unwrap_or("this server")
            ),
        ));
    }
    if listing["proof_required"].as_bool() == Some(true)
        && (row["proof_asset_id"].as_i64().is_none() || row["proof_digest"].as_str().is_none())
    {
        return Err(SoftwareError::field(
            "asset",
            "That setup file has no matching operator .proof.json asset. Publish the proof beside the archive and refresh the list.",
        ));
    }
    Ok(Pin {
        repository: listing["repository"].as_str().unwrap_or("").to_owned(),
        repository_id,
        release_id,
        asset_id,
        tag: tag.to_owned(),
        target: target.to_owned(),
        digest,
        name: row["name"].as_str().unwrap_or("setup").to_owned(),
        bytes: row["bytes"].as_u64().unwrap_or(0),
        prerelease: row["prerelease"].as_bool().unwrap_or(false),
        setup_commit: row["setup_commit"].as_str().map(str::to_owned),
        proof_asset_id: row["proof_asset_id"].as_i64(),
        proof_name: row["proof_name"].as_str().map(str::to_owned),
        proof_digest: row["proof_digest"].as_str().and_then(normalize_digest),
        proof_bytes: row["proof_bytes"].as_u64(),
    })
}

/// The archive check code, lowercase hex without a `sha256:` prefix.
pub(crate) fn digest_of(path: &std::path::Path) -> std::io::Result<String> {
    transport::sha256_of(path)
}

/// Compare exact published assets across instances. Local release numbers
/// and tags alone cannot establish equal bytes.
pub(crate) fn same_asset(a: &Value, b: &Value) -> bool {
    let digest = |value: &Value| {
        value["digest"]
            .as_str()
            .or_else(|| value["archive_sha256"].as_str())
            .and_then(normalize_digest)
    };
    ["repository_id", "release_id", "asset_id"]
        .iter()
        .all(|key| a[key].as_i64().is_some_and(|id| id > 0) && a[key] == b[key])
        && ["tag", "target"]
            .iter()
            .all(|key| a[key].as_str().is_some_and(|text| !text.is_empty()) && a[key] == b[key])
        && digest(a).is_some()
        && digest(a) == digest(b)
}
