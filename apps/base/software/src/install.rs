//! Out-of-transaction preparation for software install and release-trust
//! operations: read disk policy/uploads/replay and GitHub listings without
//! holding a pooled connection, then recheck authority, live job state and the
//! selected release inside the database transaction (ADR 38).
use crate::{
    github, jobs, release_proof, review, status, transport, Review, Software, SoftwareError,
    SoftwareResult, MANAGE, STEP_UP,
};
use bilibi_authz::authorize_operator;
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_system_instance::Instance;
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

#[derive(Deserialize, Serialize)]
struct PreparedInstall {
    watermark: Value,
    disk_unchanged: bool,
    has_paths: bool,
    policy: std::result::Result<release_proof::Policy, String>,
    replay: std::result::Result<Option<release_proof::Replay>, String>,
    uploads: Vec<(String, Value)>,
    running_sha256: Option<String>,
    local_release: Option<status::LocalRelease>,
    installer_activation: std::result::Result<(), String>,
    github: Option<Value>,
}

#[derive(Deserialize, Serialize)]
struct PreparedTrust {
    watermark: Value,
    disk_unchanged: bool,
    has_paths: bool,
    current: std::result::Result<Value, String>,
    installer_activation: std::result::Result<(), String>,
}

#[derive(Serialize)]
struct InstallDiskFacts {
    has_paths: bool,
    policy: std::result::Result<release_proof::Policy, String>,
    replay: std::result::Result<Option<release_proof::Replay>, String>,
    uploads: Vec<(String, Value)>,
    running_sha256: Option<String>,
    local_release: Option<status::LocalRelease>,
    installer_activation: std::result::Result<(), String>,
}

fn read_install_disk(paths: Option<&transport::Paths>) -> InstallDiskFacts {
    let Some(paths) = paths else {
        return InstallDiskFacts {
            has_paths: false,
            policy: Err(
                "This program is not running from an installed instance, so it cannot install a release."
                    .into(),
            ),
            replay: Ok(None),
            uploads: Vec::new(),
            running_sha256: None,
            local_release: None,
            installer_activation: Err(
                "This program is not running from an installed instance.".into(),
            ),
        };
    };
    let policy = release_proof::Policy::load(paths);
    let replay = release_proof::load_replay(paths);
    let uploads = paths.uploads();
    let local_release = status::read_local_release(paths);
    let running_sha256 = local_release.as_ref().and_then(|local| local.sha.clone());
    let installer_activation = paths.require_installer_activation();
    InstallDiskFacts {
        has_paths: true,
        policy,
        replay,
        uploads,
        running_sha256,
        local_release,
        installer_activation,
    }
}

impl Software {
    /// Authorize, read the GitHub refresh setting, release the database
    /// connection, then load disk policy/uploads/replay and fetch the fresh
    /// GitHub listing (and optional staging setup commit).
    pub(crate) async fn prepare_install(
        &self,
        db: &mut Db,
        scope: &Scope,
        input: &Value,
    ) -> Result<Value> {
        let github_install = input.get("asset").is_some();
        let (refresh_minutes, watermark) = {
            let client = db.get().await?;
            authorize_operator(&**client, scope, MANAGE).await?;
            let refresh = if github_install {
                Some(self.github_refresh_minutes(&**client).await?)
            } else {
                None
            };
            (refresh, jobs::watermark(&**client).await?)
        };
        db.release();
        let paths = self.paths.clone();
        let disk = tokio::task::spawn_blocking(move || read_install_disk(paths.as_ref()))
            .await
            .map_err(|_| Error::Internal)?;
        let github = match (refresh_minutes, &disk.policy) {
            (Some(refresh_minutes), Ok(policy)) => {
                // Ask GitHub now, including pre-releases, so a file replaced
                // after review is refused here. A rate limit still serves the
                // saved list; the download checks the file again.
                let mut listing = self
                    .github_listing_prepared(Some(scope), refresh_minutes, true, true, policy)
                    .await
                    .listing;
                if input.get("staging").is_some() {
                    if let Ok(pin) = github::pin_from_listing(&listing, input) {
                        let commit = github::setup_commit(self, scope, &pin).await;
                        if let Some(row) = listing["releases"].as_array_mut().and_then(|rows| {
                            rows.iter_mut()
                                .find(|row| row["asset_id"].as_i64() == Some(pin.asset_id))
                        }) {
                            row["setup_commit"] = json!(commit);
                        }
                    }
                }
                Some(listing)
            }
            _ => None,
        };
        let paths = self.paths.clone();
        let fresh = tokio::task::spawn_blocking(move || read_install_disk(paths.as_ref()))
            .await
            .map_err(|_| Error::Internal)?;
        let disk_unchanged = serde_json::to_value(&disk).map_err(|_| Error::Internal)?
            == serde_json::to_value(&fresh).map_err(|_| Error::Internal)?;
        let prepared = PreparedInstall {
            disk_unchanged,
            watermark,
            has_paths: disk.has_paths,
            policy: disk.policy,
            replay: disk.replay,
            uploads: disk.uploads,
            running_sha256: disk.running_sha256,
            local_release: disk.local_release,
            installer_activation: disk.installer_activation,
            github,
        };
        serde_json::to_value(prepared).map_err(|_| Error::Internal)
    }

    pub(crate) async fn review_install_prepared(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &Value,
        prepared: Option<&Value>,
    ) -> SoftwareResult<Review> {
        authorize_operator(client, scope, MANAGE).await?;
        let prepared: PreparedInstall = match prepared {
            Some(value) => serde_json::from_value(value.clone()).map_err(|_| Error::Internal)?,
            None => return Err(Error::Internal.into()),
        };
        self.check_install_snapshot(client, &prepared).await?;
        self.install_review_with(client, scope, input, &prepared)
            .await
    }

    pub(crate) async fn install_in_prepared(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
        prepared: Option<&Value>,
    ) -> SoftwareResult<Value> {
        authorize_operator(tx.sql(), scope, MANAGE).await?;
        let prepared: PreparedInstall = match prepared {
            Some(value) => serde_json::from_value(value.clone()).map_err(|_| Error::Internal)?,
            None => return Err(Error::Internal.into()),
        };
        self.check_install_snapshot(tx.sql(), &prepared).await?;
        let review = self
            .install_review_with(tx.sql(), scope, input, &prepared)
            .await?;
        self.step_up.require(scope, STEP_UP, &review.target).await?;
        prepared
            .installer_activation
            .map_err(|message| SoftwareError::field("installer", &message))?;
        let kind = review.request["source"]["kind"].as_str();
        let downloads = kind == Some("github");
        let steps = jobs::install_steps(downloads);
        let new = jobs::NewJob {
            kind: "install",
            request: review.request.clone(),
            review: review.facts.clone(),
            undo_of: None,
            switch: review.switch.clone(),
            steps,
        };
        self.queue_checked(tx, scope, new, &review, true, Some(prepared.watermark))
            .await
    }

    async fn check_install_snapshot(
        &self,
        client: &(impl GenericClient + Sync),
        prepared: &PreparedInstall,
    ) -> SoftwareResult<()> {
        if !prepared.disk_unchanged || jobs::watermark(client).await? != prepared.watermark {
            return Err(SoftwareError::field(
                "release",
                "The release or trust settings changed, review again.",
            ));
        }
        Ok(())
    }

    async fn install_review_with(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &Value,
        prepared: &PreparedInstall,
    ) -> SoftwareResult<Review> {
        let instance = Instance::resolve(&self.settings, client).await?;
        let active = jobs::active(client, scope.tenant()).await?;
        let github_install = input.get("asset").is_some();
        if !prepared.has_paths {
            return Err(SoftwareError::field(
                "release",
                "This program is not running from an installed instance, so it cannot install a release.",
            ));
        }
        let policy = prepared
            .policy
            .as_ref()
            .map_err(|message| SoftwareError::field("release", message))?;
        let mut review = review::install(
            &instance,
            &self.composition,
            active.as_ref(),
            input,
            prepared.github.as_ref(),
            &review::Held {
                uploads: &prepared.uploads,
                running_sha256: prepared.running_sha256.as_deref(),
                enabled_plugins: &jobs::enabled_plugins(client, scope.tenant()).await?,
            },
        )?;
        let source = &mut review.request["source"];
        if github_install {
            source["workflow"] = json!(policy.workflow);
            source["fingerprint"] = json!(policy.fingerprint);
        }
        let replay = prepared
            .replay
            .as_ref()
            .map_err(|message| SoftwareError::field("release", message))?;
        policy
            .check_admission(source)
            .and_then(|()| {
                release_proof::check_replay_loaded(
                    replay.as_ref(),
                    source["tag"].as_str().unwrap_or(""),
                )
            })
            .map_err(|message| SoftwareError::field("release", &message))?;
        review.facts["current_asset"] = self
            .installed_asset_from_local(client, scope, prepared.local_release.as_ref())
            .await?;
        Ok(review)
    }

    /// Read current release trust and installer activation off the database
    /// connection before reviewing or committing a release-trust change.
    pub(crate) async fn prepare_trust(&self, db: &mut Db, scope: &Scope) -> Result<Value> {
        let watermark = {
            let client = db.get().await?;
            authorize_operator(&**client, scope, MANAGE).await?;
            jobs::watermark(&**client).await?
        };
        db.release();
        let paths = self.paths.clone();
        let prepared = tokio::task::spawn_blocking(move || match paths.as_ref() {
            Some(paths) => PreparedTrust {
                watermark: watermark.clone(),
                disk_unchanged: true,
                has_paths: true,
                current: release_proof::facts(paths),
                installer_activation: paths.require_installer_activation(),
            },
            None => PreparedTrust {
                watermark,
                disk_unchanged: true,
                has_paths: false,
                current: Err("This program is not running from an installed instance.".into()),
                installer_activation: Err(
                    "This program is not running from an installed instance.".into(),
                ),
            },
        })
        .await
        .map_err(|_| Error::Internal)?;
        let paths = self.paths.clone();
        let (current, activation) = tokio::task::spawn_blocking(move || match paths.as_ref() {
            Some(paths) => (
                release_proof::facts(paths),
                paths.require_installer_activation(),
            ),
            None => (
                Err("This program is not running from an installed instance.".into()),
                Err("This program is not running from an installed instance.".into()),
            ),
        })
        .await
        .map_err(|_| Error::Internal)?;
        let mut prepared = prepared;
        prepared.disk_unchanged =
            current == prepared.current && activation == prepared.installer_activation;
        serde_json::to_value(prepared).map_err(|_| Error::Internal)
    }

    pub(crate) async fn review_trust_prepared(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &Value,
        prepared: Option<&Value>,
    ) -> SoftwareResult<Review> {
        authorize_operator(client, scope, MANAGE).await?;
        let prepared: PreparedTrust = match prepared {
            Some(value) => serde_json::from_value(value.clone()).map_err(|_| Error::Internal)?,
            None => return Err(Error::Internal.into()),
        };
        self.check_trust_snapshot(client, &prepared).await?;
        self.trust_review_with(client, scope, input, &prepared)
            .await
    }

    pub(crate) async fn trust_in_prepared(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
        prepared: Option<&Value>,
    ) -> SoftwareResult<Value> {
        authorize_operator(tx.sql(), scope, MANAGE).await?;
        let prepared: PreparedTrust = match prepared {
            Some(value) => serde_json::from_value(value.clone()).map_err(|_| Error::Internal)?,
            None => return Err(Error::Internal.into()),
        };
        self.check_trust_snapshot(tx.sql(), &prepared).await?;
        let review = self
            .trust_review_with(tx.sql(), scope, input, &prepared)
            .await?;
        self.step_up.require(scope, STEP_UP, &review.target).await?;
        prepared
            .installer_activation
            .map_err(|message| SoftwareError::field("installer", &message))?;
        let new = jobs::NewJob {
            kind: "trust",
            request: review.request.clone(),
            review: review.facts.clone(),
            undo_of: None,
            switch: "auto".into(),
            steps: jobs::trust_steps(),
        };
        self.queue_checked(tx, scope, new, &review, true, Some(prepared.watermark))
            .await
    }

    async fn check_trust_snapshot(
        &self,
        client: &(impl GenericClient + Sync),
        prepared: &PreparedTrust,
    ) -> SoftwareResult<()> {
        if !prepared.disk_unchanged || jobs::watermark(client).await? != prepared.watermark {
            return Err(SoftwareError::field(
                "trust",
                "The release or trust settings changed, review again.",
            ));
        }
        Ok(())
    }

    async fn trust_review_with(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &Value,
        prepared: &PreparedTrust,
    ) -> SoftwareResult<Review> {
        if let Some(job) = jobs::active(client, scope.tenant()).await? {
            return Err(SoftwareError::field(
                "job",
                &format!(
                    "Job {} is {} on this instance. Wait for it to finish before changing release trust.",
                    job.id, job.state
                ),
            ));
        }
        let change = release_proof::review_change(input)
            .map_err(|(field, message)| SoftwareError::field(&field, &message))?;
        if !prepared.has_paths {
            return Err(SoftwareError::field(
                "trust",
                "This program is not running from an installed instance.",
            ));
        }
        let current = prepared
            .current
            .as_ref()
            .map_err(|message| SoftwareError::field("trust", message))?
            .clone();
        let method = if change.facts["kind"] == "operator" {
            "operator Ed25519 signatures"
        } else {
            "GitHub artifact attestations"
        };
        let summary = format!(
            "Trust {method} from {} ({}) starting at {}",
            change.facts["repository"].as_str().unwrap_or(""),
            change.facts["repository_id"],
            change.facts["minimum_tag"].as_str().unwrap_or("")
        );
        let target = format!(
            "release trust: {}",
            serde_json::to_string(&change.facts).map_err(|_| Error::Internal)?
        );
        Ok(Review {
            target,
            request: change.request,
            facts: json!({
                "summary": summary,
                "current": current,
                "new": change.facts,
                "warnings": ["Only releases matching this one proof method, repository, workflow and tag floor will be accepted. There is no fallback."],
                "checks": ["The repository name and immutable number are pinned", "The exact workflow identity is pinned", "Operator signatures verify offline with the pinned public key"],
                "steps": jobs::trust_steps().iter().map(|step| json!({"seq": step.seq, "key": step.key, "label": step.label, "pauses": step.pauses})).collect::<Vec<_>>(),
                "step_up": [STEP_UP],
            }),
            switch: "auto".into(),
        })
    }
}
